package dev.minamorl.schorl.quest

import android.util.Log
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.net.InetSocketAddress
import java.net.Socket
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Resilient single-TCP connection to the Linux `schorl-native` host
 * (default `127.0.0.1:27189` over `adb reverse tcp:27189 tcp:27189`, or LAN).
 */
class HostConnection(
    private val host: String,
    private val port: Int,
    private val onVideoFrame: (SchorlProtocol.VideoFrameMsg) -> Unit,
    private val onSceneLayout: (SchorlProtocol.SceneLayoutMsg) -> Unit,
    private val onShaderSource: (SchorlProtocol.ShaderSourceMsg) -> Unit,
    private val onHostCursor: (SchorlProtocol.HostCursorMsg) -> Unit,
    private val onDisconnected: () -> Unit
) {
    private val running = AtomicBoolean(false)
    private val outbound = LinkedBlockingQueue<(DataOutputStream) -> Unit>(64)
    @Volatile
    private var activeSocket: Socket? = null
    private var readerThread: Thread? = null
    private var writerThread: Thread? = null

    fun start() {
        if (!running.compareAndSet(false, true)) return
        readerThread = Thread(::readLoop, "schorl-net-read").apply { isDaemon = true; start() }
        writerThread = Thread(::writeLoop, "schorl-net-write").apply { isDaemon = true; start() }
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        runCatching { activeSocket?.close() }
        activeSocket = null
        readerThread?.interrupt()
        writerThread?.interrupt()
    }

    fun sendReqKeyframe() {
        enqueue { out -> SchorlProtocol.writeReqKeyframe(out) }
    }

    fun sendShaderStatus(shaderId: Int, ok: Boolean, log: String) {
        enqueue { out -> SchorlProtocol.writeShaderStatus(out, shaderId, ok, log) }
    }

    fun sendControllerState(
        hand: Int, buttons: Int,
        ox: Float, oy: Float, oz: Float,
        dx: Float, dy: Float, dz: Float,
        sx: Float, sy: Float,
        qx: Float, qy: Float, qz: Float, qw: Float
    ) {
        // Drop stale controller messages if socket is momentarily slow
        if (outbound.remainingCapacity() < 8) return
        enqueue { out ->
            SchorlProtocol.writeControllerState(
                out, hand, buttons, ox, oy, oz, dx, dy, dz, sx, sy, qx, qy, qz, qw
            )
        }
    }

    fun sendTelemetry(
        displayFps: Float,
        decodeFps: Float,
        gpuFrameMs: Float,
        decodeDrops: Int,
        activeShaderId: Int
    ) {
        enqueue { out ->
            SchorlProtocol.writeTelemetry(out, displayFps, decodeFps, gpuFrameMs, decodeDrops, activeShaderId)
        }
    }

    fun sendHeadPose(
        px: Float, py: Float, pz: Float,
        qx: Float, qy: Float, qz: Float, qw: Float
    ) {
        if (outbound.remainingCapacity() < 8) return
        enqueue { out ->
            SchorlProtocol.writeHeadPose(out, px, py, pz, qx, qy, qz, qw)
        }
    }

    private fun enqueue(task: (DataOutputStream) -> Unit) {
        if (!running.get()) return
        outbound.offer(task)
    }

    @Volatile
    private var activeOut: DataOutputStream? = null

    private fun readLoop() {
        while (running.get()) {
            var socket: Socket? = null
            try {
                Log.i(TAG, "Connecting to schorl-native at $host:$port ...")
                socket = Socket()
                socket.tcpNoDelay = true
                socket.connect(InetSocketAddress(host, port), 2000)
                activeSocket = socket
                activeOut = DataOutputStream(BufferedOutputStream(socket.getOutputStream(), 16 * 1024))
                val input = DataInputStream(BufferedInputStream(socket.getInputStream(), 256 * 1024))
                Log.i(TAG, "Connected to schorl-native at $host:$port")
                sendReqKeyframe()

                while (running.get()) {
                    when (val msg = SchorlProtocol.readHostMessage(input)) {
                        is SchorlProtocol.HostMessage.Video -> onVideoFrame(msg.msg)
                        is SchorlProtocol.HostMessage.Layout -> onSceneLayout(msg.msg)
                        is SchorlProtocol.HostMessage.Shader -> onShaderSource(msg.msg)
                        is SchorlProtocol.HostMessage.Cursor -> onHostCursor(msg.msg)
                    }
                }
            } catch (e: Exception) {
                if (running.get()) {
                    Log.w(TAG, "Host connection closed/failed: ${e.message}")
                }
            } finally {
                activeOut = null
                activeSocket = null
                runCatching { socket?.close() }
                onDisconnected()
            }

            if (running.get()) {
                try {
                    Thread.sleep(750)
                } catch (_: InterruptedException) {
                    break
                }
            }
        }
    }

    private fun writeLoop() {
        while (running.get()) {
            try {
                val task = outbound.take()
                val out = activeOut ?: continue
                task(out)
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                Log.w(TAG, "Outbound write failed: ${e.message}")
                runCatching { activeSocket?.close() }
            }
        }
    }

    companion object {
        private const val TAG = "SchorlHostConn"
    }
}
