package dev.minamorl.schorl.quest

import java.io.DataInputStream
import java.io.DataOutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder

object SchorlProtocol {
    const val MAGIC = 0x53434E4C // "SCNL"
    const val DEFAULT_PORT = 27189
    const val MAX_PAYLOAD_BYTES = 16 * 1024 * 1024

    // Host -> Quest
    const val MSG_VIDEO_FRAME = 0x01
    const val MSG_SCENE_LAYOUT = 0x02
    const val MSG_SHADER_SOURCE = 0x03
    const val MSG_HOST_CURSOR = 0x04

    // Quest -> Host
    const val MSG_CONTROLLER_STATE = 0x81
    const val MSG_REQ_KEYFRAME = 0x82
    const val MSG_SHADER_STATUS = 0x83
    const val MSG_CLIENT_TELEMETRY = 0x84
    const val MSG_HEAD_POSE = 0x85

    const val VIDEO_FLAG_KEYFRAME = 1

    // OpenXR 1.1 XrSpaceLocationFlagBits encoded in 0x81 payload byte 2 (0 on legacy clients).
    const val CTRL_POSE_ORIENTATION_VALID = 1 shl 0
    const val CTRL_POSE_POSITION_VALID = 1 shl 1
    const val CTRL_POSE_ORIENTATION_TRACKED = 1 shl 2
    const val CTRL_POSE_POSITION_TRACKED = 1 shl 3
    const val CTRL_POSE_FLAGS_PRESENT = 1 shl 7

    data class VideoFrameMsg(
        val width: Int,
        val height: Int,
        val seq: Long,
        val ptsUs: Long,
        val isKeyframe: Boolean,
        val annexB: ByteArray
    )

    data class SceneLayoutMsg(
        val count: Int,
        val floatData: FloatArray, // 13 floats per window: pos(3), quat(4), size(2), uv(4)
        val intData: IntArray      // 2 ints per window: flags, windowId
    )

    data class ShaderSourceMsg(
        val shaderId: Int,
        val format: Int,
        val glslSource: String
    )

    data class HostCursorMsg(
        val windowId: Int,
        val u: Float,
        val v: Float,
        val flags: Int
    )

    sealed interface HostMessage {
        data class Video(val msg: VideoFrameMsg) : HostMessage
        data class Layout(val msg: SceneLayoutMsg) : HostMessage
        data class Shader(val msg: ShaderSourceMsg) : HostMessage
        data class Cursor(val msg: HostCursorMsg) : HostMessage
    }

    fun readHostMessage(input: DataInputStream): HostMessage {
        val magic = input.readInt()
        require(magic == MAGIC) { "Invalid SCNL magic: 0x${magic.toString(16)}" }
        val msgType = input.readUnsignedByte()
        input.readUnsignedByte() // flags
        input.readUnsignedShort() // reserved
        val payloadLen = input.readInt()
        require(payloadLen in 0..MAX_PAYLOAD_BYTES) { "Invalid payload length: $payloadLen" }

        val payload = ByteArray(payloadLen)
        if (payloadLen > 0) {
            input.readFully(payload)
        }
        val bb = ByteBuffer.wrap(payload).order(ByteOrder.BIG_ENDIAN)

        return when (msgType) {
            MSG_VIDEO_FRAME -> {
                require(payloadLen >= 20) { "VIDEO_FRAME too short: $payloadLen" }
                val width = bb.short.toInt() and 0xFFFF
                val height = bb.short.toInt() and 0xFFFF
                val seq = bb.int.toLong() and 0xFFFF_FFFFL
                val ptsUs = bb.long
                val flags = bb.get().toInt() and 0xFF
                bb.position(20)
                val annexB = ByteArray(payloadLen - 20)
                bb.get(annexB)
                HostMessage.Video(
                    VideoFrameMsg(
                        width = width,
                        height = height,
                        seq = seq,
                        ptsUs = ptsUs,
                        isKeyframe = (flags and VIDEO_FLAG_KEYFRAME) != 0,
                        annexB = annexB
                    )
                )
            }

            MSG_SCENE_LAYOUT -> {
                require(payloadLen >= 4) { "SCENE_LAYOUT too short: $payloadLen" }
                val count = bb.int.coerceIn(0, 16)
                require(payloadLen >= 4 + count * 68) { "SCENE_LAYOUT truncated for $count windows" }
                val floats = FloatArray(count * 13)
                val ints = IntArray(count * 2)
                for (i in 0 until count) {
                    val windowId = bb.int
                    val fBase = i * 13
                    // pos(3), quat(4), size(2), uv(4) = 13 floats
                    for (k in 0 until 13) {
                        floats[fBase + k] = bb.float
                    }
                    val flags = bb.int
                    bb.int // pixel_w
                    bb.int // pixel_h
                    ints[i * 2] = flags
                    ints[i * 2 + 1] = windowId
                }
                HostMessage.Layout(SceneLayoutMsg(count, floats, ints))
            }

            MSG_SHADER_SOURCE -> {
                require(payloadLen >= 8) { "SHADER_SOURCE too short: $payloadLen" }
                val shaderId = bb.int
                val format = bb.get().toInt() and 0xFF
                val glsl = String(payload, 8, payloadLen - 8, Charsets.UTF_8)
                HostMessage.Shader(ShaderSourceMsg(shaderId, format, glsl))
            }

            MSG_HOST_CURSOR -> {
                require(payloadLen >= 16) { "HOST_CURSOR too short: $payloadLen" }
                val windowId = bb.int
                val u = bb.float
                val v = bb.float
                val flags = bb.int
                HostMessage.Cursor(HostCursorMsg(windowId, u, v, flags))
            }

            else -> throw IllegalArgumentException("Unknown host msg_type 0x${msgType.toString(16)}")
        }
    }

    private fun writePacket(out: DataOutputStream, msgType: Int, payload: ByteArray) {
        out.writeInt(MAGIC)
        out.writeByte(msgType)
        out.writeByte(0)
        out.writeShort(0)
        out.writeInt(payload.size)
        if (payload.isNotEmpty()) {
            out.write(payload)
        }
        out.flush()
    }

    fun writeReqKeyframe(out: DataOutputStream) {
        writePacket(out, MSG_REQ_KEYFRAME, ByteArray(0))
    }

    fun writeShaderStatus(out: DataOutputStream, shaderId: Int, ok: Boolean, log: String) {
        val logBytes = log.toByteArray(Charsets.UTF_8)
        val bb = ByteBuffer.allocate(8 + logBytes.size).order(ByteOrder.BIG_ENDIAN)
        bb.putInt(shaderId)
        bb.put(if (ok) 1 else 0)
        bb.put(0)
        bb.put(0)
        bb.put(0)
        bb.put(logBytes)
        writePacket(out, MSG_SHADER_STATUS, bb.array())
    }

    fun writeControllerState(
        out: DataOutputStream,
        hand: Int,
        buttons: Int,
        ox: Float, oy: Float, oz: Float,
        dx: Float, dy: Float, dz: Float,
        sx: Float, sy: Float,
        qx: Float, qy: Float, qz: Float, qw: Float,
        poseFlags: Int = 0
    ) {
        val bb = ByteBuffer.allocate(52).order(ByteOrder.BIG_ENDIAN)
        bb.put(hand.toByte())
        bb.put(buttons.toByte())
        bb.put((poseFlags and 0xFF).toByte())
        bb.put(0)
        bb.putFloat(ox); bb.putFloat(oy); bb.putFloat(oz)
        bb.putFloat(dx); bb.putFloat(dy); bb.putFloat(dz)
        bb.putFloat(sx); bb.putFloat(sy)
        bb.putFloat(qx); bb.putFloat(qy); bb.putFloat(qz); bb.putFloat(qw)
        writePacket(out, MSG_CONTROLLER_STATE, bb.array())
    }

    fun writeTelemetry(
        out: DataOutputStream,
        displayFps: Float,
        decodeFps: Float,
        gpuFrameMs: Float,
        decodeDrops: Int,
        activeShaderId: Int
    ) {
        val bb = ByteBuffer.allocate(20).order(ByteOrder.BIG_ENDIAN)
        bb.putFloat(displayFps)
        bb.putFloat(decodeFps)
        bb.putFloat(gpuFrameMs)
        bb.putInt(decodeDrops)
        bb.putInt(activeShaderId)
        writePacket(out, MSG_CLIENT_TELEMETRY, bb.array())
    }

    fun writeHeadPose(
        out: DataOutputStream,
        px: Float, py: Float, pz: Float,
        qx: Float, qy: Float, qz: Float, qw: Float
    ) {
        val bb = ByteBuffer.allocate(28).order(ByteOrder.BIG_ENDIAN)
        bb.putFloat(px); bb.putFloat(py); bb.putFloat(pz)
        bb.putFloat(qx); bb.putFloat(qy); bb.putFloat(qz); bb.putFloat(qw)
        writePacket(out, MSG_HEAD_POSE, bb.array())
    }
}
