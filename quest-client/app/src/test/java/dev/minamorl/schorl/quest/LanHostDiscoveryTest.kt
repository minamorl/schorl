package dev.minamorl.schorl.quest

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class LanHostDiscoveryTest {
    @Test
    fun parsesValidBeaconAndRejectsMalformedOrLoopback() {
        val parsed = LanHostDiscovery.parseBeacon(
            "SCHORL_BEACON_V1 port=27189 host=nixos mode=mirror panels=3\n",
            "192.168.11.10"
        )
        assertEquals(
            LanHostDiscovery.DiscoveredHost(
                host = "192.168.11.10",
                port = 27189,
                hostname = "nixos",
                mode = "mirror",
                panels = 3
            ),
            parsed
        )

        assertNull(LanHostDiscovery.parseBeacon("SCHORL_BEACON_V1 port=27189 host=nixos", "127.0.0.1"))
        assertNull(LanHostDiscovery.parseBeacon("WRONG port=27189", "192.168.11.10"))
        assertNull(LanHostDiscovery.parseBeacon("SCHORL_BEACON_V1 port=0", "192.168.11.10"))
        assertNull(LanHostDiscovery.parseBeacon("SCHORL_BEACON_V1 host=nixos", "192.168.11.10"))
    }

    @Test
    fun candidateOrderPrioritizesUsbThenIntentThenSavedLanWithoutDuplicates() {
        val candidates = LanHostDiscovery.buildInitialCandidates(
            explicitHost = "192.168.11.10",
            explicitPort = 27189,
            savedLanHost = "192.168.11.20",
            savedLanPort = 27189
        )
        assertEquals(3, candidates.size)
        assertEquals("127.0.0.1", candidates[0].host)
        assertEquals("usb-reverse", candidates[0].source)
        assertEquals("192.168.11.10", candidates[1].host)
        assertEquals("intent-lan", candidates[1].source)
        assertEquals("192.168.11.20", candidates[2].host)
        assertEquals("saved-lan", candidates[2].source)

        // Deduplicates when explicit and saved match, and when launched from Quest launcher icon (explicitHost=null)
        val launcherOnly = LanHostDiscovery.buildInitialCandidates(
            explicitHost = null,
            explicitPort = 27189,
            savedLanHost = "192.168.11.10",
            savedLanPort = 27189
        )
        assertEquals(2, launcherOnly.size)
        assertEquals("127.0.0.1", launcherOnly[0].host)
        assertEquals("192.168.11.10", launcherOnly[1].host)

        val usbExplicit = LanHostDiscovery.buildInitialCandidates(
            explicitHost = "127.0.0.1",
            explicitPort = 27189,
            savedLanHost = "192.168.11.10",
            savedLanPort = 27189
        )
        assertEquals(2, usbExplicit.size)
        assertTrue(usbExplicit[0].connectTimeoutMs < usbExplicit[1].connectTimeoutMs)
    }
}
