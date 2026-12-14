package dev.minamorl.schorl.quest

import android.media.MediaCodec
import android.media.MediaFormat
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.util.Log
import android.view.Surface
import java.nio.ByteBuffer
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong

/**
 * Low-latency hardware H.264 Annex-B MediaCodec decoder feeding an Android
 * SurfaceTexture directly for Quest 3 OpenXR shader sampling.
 *
 * Uses asynchronous MediaCodec.Callback on a dedicated HandlerThread so
 * decoded outputs are released immediately without artificial pending-frame
 * bottlenecks.
 */
class AtlasVideoDecoder(
    private val onSizeChanged: (width: Int, height: Int) -> Unit,
    private val onRequestKeyframe: () -> Unit,
    private val onFrameRendered: () -> Unit = {}
) {
    private val handlerThread = HandlerThread("schorl-mediacodec").apply { start() }
    private val handler = Handler(handlerThread.looper)

    @Volatile
    private var outputSurface: Surface? = null
    private var codec: MediaCodec? = null
    private var codecWidth = 0
    private var codecHeight = 0
    private var awaitingKeyframe = true

    private val inputIndices = ArrayBlockingQueue<Int>(16)
    private val pendingUnits = ArrayBlockingQueue<SchorlProtocol.VideoFrameMsg>(8)

    private val decodedCounter = AtomicLong(0)
    private val dropCounter = AtomicInteger(0)
    @Volatile
    private var lastDecodeRateCheckNs = System.nanoTime()
    @Volatile
    private var lastDecodeCountSnapshot = 0L
    @Volatile
    var latestDecodeFps: Float = 0f
        private set

    fun totalDrops(): Int = dropCounter.get()

    fun sampleDecodeFps(): Float {
        val now = System.nanoTime()
        val dtSec = (now - lastDecodeRateCheckNs) / 1e9f
        if (dtSec >= 0.5f) {
            val cur = decodedCounter.get()
            latestDecodeFps = (cur - lastDecodeCountSnapshot) / dtSec
            lastDecodeCountSnapshot = cur
            lastDecodeRateCheckNs = now
        }
        return latestDecodeFps
    }

    fun setSurface(surface: Surface?) {
        handler.post {
            releaseCodecLocked()
            outputSurface = surface
            awaitingKeyframe = true
            if (surface != null) {
                onRequestKeyframe()
            }
        }
    }

    fun offerFrame(msg: SchorlProtocol.VideoFrameMsg) {
        handler.post {
            handleFrameLocked(msg)
        }
    }

    fun resetForReconnect() {
        handler.post {
            releaseCodecLocked()
            awaitingKeyframe = true
        }
    }

    fun close() {
        handler.post {
            releaseCodecLocked()
            outputSurface = null
        }
        handlerThread.quitSafely()
    }

    private fun handleFrameLocked(msg: SchorlProtocol.VideoFrameMsg) {
        val surface = outputSurface
        if (surface == null || !surface.isValid) {
            dropCounter.incrementAndGet()
            return
        }

        val sizeChanged = (codec == null || codecWidth != msg.width || codecHeight != msg.height)
        if (sizeChanged || awaitingKeyframe) {
            if (!msg.isKeyframe) {
                dropCounter.incrementAndGet()
                return
            }
            val (sps, pps) = extractSpsPps(msg.annexB)
            if (sps == null || pps == null) {
                Log.w(TAG, "Keyframe missing SPS/PPS; requesting fresh keyframe")
                dropCounter.incrementAndGet()
                onRequestKeyframe()
                return
            }
            if (!configureCodecLocked(msg.width, msg.height, sps, pps, surface)) {
                dropCounter.incrementAndGet()
                onRequestKeyframe()
                return
            }
            awaitingKeyframe = false
            onSizeChanged(msg.width, msg.height)
        }

        // Keep queue bounded for lowest latency; drop stale non-keyframe if backed up
        while (pendingUnits.remainingCapacity() == 0) {
            val stale = pendingUnits.poll()
            if (stale != null) {
                dropCounter.incrementAndGet()
                if (stale.isKeyframe) {
                    awaitingKeyframe = true
                }
            }
        }
        pendingUnits.offer(msg)
        pumpInputsLocked()
    }

    private fun configureCodecLocked(
        width: Int,
        height: Int,
        sps: ByteArray,
        pps: ByteArray,
        surface: Surface
    ): Boolean {
        releaseCodecLocked()
        return try {
            val format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, width, height)
            format.setByteBuffer("csd-0", ByteBuffer.wrap(sps))
            format.setByteBuffer("csd-1", ByteBuffer.wrap(pps))
            format.setInteger(MediaFormat.KEY_FRAME_RATE, 60)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
            }

            val created = MediaCodec.createDecoderByType(MediaFormat.MIMETYPE_VIDEO_AVC)
            created.setCallback(object : MediaCodec.Callback() {
                override fun onInputBufferAvailable(mc: MediaCodec, index: Int) {
                    if (mc !== codec) return
                    inputIndices.offer(index)
                    pumpInputsLocked()
                }

                override fun onOutputBufferAvailable(
                    mc: MediaCodec,
                    index: Int,
                    info: MediaCodec.BufferInfo
                ) {
                    if (mc !== codec) return
                    try {
                        mc.releaseOutputBuffer(index, true)
                        decodedCounter.incrementAndGet()
                        onFrameRendered()
                    } catch (e: Exception) {
                        Log.e(TAG, "releaseOutputBuffer failed", e)
                        releaseCodecLocked()
                        awaitingKeyframe = true
                        onRequestKeyframe()
                    }
                }

                override fun onError(mc: MediaCodec, e: MediaCodec.CodecException) {
                    Log.e(TAG, "MediaCodec error: ${e.diagnosticInfo}", e)
                    if (mc === codec) {
                        releaseCodecLocked()
                        awaitingKeyframe = true
                        onRequestKeyframe()
                    }
                }

                override fun onOutputFormatChanged(mc: MediaCodec, format: MediaFormat) {
                    Log.i(TAG, "Decoder output format: $format")
                }
            }, handler)

            created.configure(format, surface, null, 0)
            created.start()
            codec = created
            codecWidth = width
            codecHeight = height
            Log.i(TAG, "Configured H.264 low-latency decoder ${width}x${height}")
            true
        } catch (e: Exception) {
            Log.e(TAG, "Failed to configure MediaCodec ${width}x${height}", e)
            releaseCodecLocked()
            false
        }
    }

    private fun pumpInputsLocked() {
        val mc = codec ?: return
        while (true) {
            val msg = pendingUnits.peek() ?: break
            val idx = inputIndices.poll() ?: break
            pendingUnits.poll()
            try {
                val buf = mc.getInputBuffer(idx)
                if (buf == null || buf.capacity() < msg.annexB.size) {
                    mc.queueInputBuffer(idx, 0, 0, msg.ptsUs, 0)
                    dropCounter.incrementAndGet()
                    continue
                }
                buf.clear()
                buf.put(msg.annexB)
                val flags = if (msg.isKeyframe) MediaCodec.BUFFER_FLAG_KEY_FRAME else 0
                mc.queueInputBuffer(idx, 0, msg.annexB.size, msg.ptsUs, flags)
            } catch (e: Exception) {
                Log.e(TAG, "queueInputBuffer failed", e)
                releaseCodecLocked()
                awaitingKeyframe = true
                onRequestKeyframe()
                break
            }
        }
    }

    private fun releaseCodecLocked() {
        inputIndices.clear()
        pendingUnits.clear()
        val old = codec
        codec = null
        codecWidth = 0
        codecHeight = 0
        if (old != null) {
            runCatching { old.stop() }
            runCatching { old.release() }
        }
    }

    private fun extractSpsPps(annexB: ByteArray): Pair<ByteArray?, ByteArray?> {
        var sps: ByteArray? = null
        var pps: ByteArray? = null
        val starts = ArrayList<Int>()
        var i = 0
        while (i + 3 < annexB.size) {
            if (annexB[i] == 0.toByte() && annexB[i + 1] == 0.toByte()) {
                if (annexB[i + 2] == 1.toByte()) {
                    starts.add(i)
                    i += 3
                    continue
                } else if (i + 3 < annexB.size && annexB[i + 2] == 0.toByte() && annexB[i + 3] == 1.toByte()) {
                    starts.add(i)
                    i += 4
                    continue
                }
            }
            i++
        }
        for (sIdx in starts.indices) {
            val start = starts[sIdx]
            val end = if (sIdx + 1 < starts.size) starts[sIdx + 1] else annexB.size
            val scLen = if (annexB[start + 2] == 1.toByte()) 3 else 4
            if (start + scLen >= end) continue
            val nalType = annexB[start + scLen].toInt() and 0x1F
            if (nalType == 7) sps = annexB.copyOfRange(start, end)
            if (nalType == 8) pps = annexB.copyOfRange(start, end)
        }
        return Pair(sps, pps)
    }

    companion object {
        private const val TAG = "SchorlVideoDecoder"
    }
}
