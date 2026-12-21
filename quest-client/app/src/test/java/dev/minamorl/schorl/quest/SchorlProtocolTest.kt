package dev.minamorl.schorl.quest

import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import java.nio.ByteBuffer
import java.nio.ByteOrder
import org.junit.Assert.assertEquals
import org.junit.Test

class SchorlProtocolTest {
    @Test
    fun writeControllerStatePreserves52ByteBasePacketAndEncodesPoseFlagsAndQuaternion() {
        val raw = ByteArrayOutputStream()
        val flags = SchorlProtocol.CTRL_POSE_FLAGS_PRESENT or
            SchorlProtocol.CTRL_POSE_ORIENTATION_VALID or
            SchorlProtocol.CTRL_POSE_POSITION_VALID or
            SchorlProtocol.CTRL_POSE_ORIENTATION_TRACKED or
            SchorlProtocol.CTRL_POSE_POSITION_TRACKED

        SchorlProtocol.writeControllerState(
            out = DataOutputStream(raw),
            hand = 1,
            buttons = 0x02,
            ox = 0.25f, oy = 1.30f, oz = -0.40f,
            dx = 0.0f, dy = 0.0f, dz = -1.0f,
            sx = 0.5f, sy = -0.25f,
            qx = 0.0f, qy = 0.0f, qz = 0.70710677f, qw = 0.70710677f,
            poseFlags = flags
        )

        val bytes = raw.toByteArray()
        assertEquals(12 + 52, bytes.size)

        val bb = ByteBuffer.wrap(bytes).order(ByteOrder.BIG_ENDIAN)
        assertEquals(SchorlProtocol.MAGIC, bb.int)
        assertEquals(SchorlProtocol.MSG_CONTROLLER_STATE, bb.get().toInt() and 0xFF)
        assertEquals(0, bb.get().toInt() and 0xFF)
        assertEquals(0, bb.short.toInt() and 0xFFFF)
        assertEquals(52, bb.int)

        assertEquals(1, bb.get().toInt() and 0xFF)
        assertEquals(0x02, bb.get().toInt() and 0xFF)
        assertEquals(flags, bb.get().toInt() and 0xFF)
        assertEquals(0, bb.get().toInt() and 0xFF)

        assertEquals(0.25f, bb.float, 1e-6f)
        assertEquals(1.30f, bb.float, 1e-6f)
        assertEquals(-0.40f, bb.float, 1e-6f)
        assertEquals(0.0f, bb.float, 1e-6f)
        assertEquals(0.0f, bb.float, 1e-6f)
        assertEquals(-1.0f, bb.float, 1e-6f)
        assertEquals(0.5f, bb.float, 1e-6f)
        assertEquals(-0.25f, bb.float, 1e-6f)
        assertEquals(0.0f, bb.float, 1e-6f)
        assertEquals(0.0f, bb.float, 1e-6f)
        assertEquals(0.70710677f, bb.float, 1e-6f)
        assertEquals(0.70710677f, bb.float, 1e-6f)
    }

    @Test
    fun writeControllerStateDefaultPoseFlagsMatchesLegacyZeroReservedBytes() {
        val raw = ByteArrayOutputStream()
        SchorlProtocol.writeControllerState(
            out = DataOutputStream(raw),
            hand = 0,
            buttons = 0x08,
            ox = 0.0f, oy = 1.2f, oz = 0.0f,
            dx = 0.0f, dy = 0.0f, dz = -1.0f,
            sx = 0.0f, sy = 0.0f,
            qx = 0.0f, qy = 0.0f, qz = 0.0f, qw = 1.0f
        )

        val bytes = raw.toByteArray()
        assertEquals(12 + 52, bytes.size)
        assertEquals(0, bytes[14].toInt() and 0xFF)
        assertEquals(0, bytes[15].toInt() and 0xFF)
    }
}
