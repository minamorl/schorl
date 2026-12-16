package dev.minamorl.schorl.quest

import android.util.Log
import java.net.DatagramPacket
import java.net.DatagramSocket
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.SocketTimeoutException

/**
 * Zero-config LAN Wi-Fi discovery and USB <-> Wi-Fi candidate endpoint planner.
 *
 * Protocol matches `crates/schorl/src/native_discovery.rs`:
 * - Probe (Quest -> LAN UDP 27190): `SCHORL_DISCOVER_V1\n`
 * - Beacon (Host -> LAN UDP 27190, 1 Hz + immediate reply):
 *   `SCHORL_BEACON_V1 port=<TCP_PORT> host=<HOSTNAME> mode=<MODE> panels=<N>\n`
 */
object LanHostDiscovery {
    const val DISCOVERY_PORT = 27190
    const val BEACON_PREFIX = "SCHORL_BEACON_V1"
    const val DISCOVER_MAGIC = "SCHORL_DISCOVER_V1"
    const val USB_LOOPBACK_HOST = "127.0.0.1"

    data class DiscoveredHost(
        val host: String,
        val port: Int,
        val hostname: String,
        val mode: String,
        val panels: Int
    )

    data class EndpointCandidate(
        val host: String,
        val port: Int,
        val connectTimeoutMs: Int,
        val source: String
    )

    /**
     * Build ordered connection attempts:
     * 1. Wired USB `127.0.0.1:<port>` (fast 350ms probe so plugging USB immediately wins)
     * 2. Explicit LAN host from launch Intent (if non-loopback)
     * 3. Last known working LAN host from SharedPreferences
     */
    fun buildInitialCandidates(
        explicitHost: String?,
        explicitPort: Int,
        savedLanHost: String?,
        savedLanPort: Int
    ): List<EndpointCandidate> {
        val out = ArrayList<EndpointCandidate>(4)
        val seen = HashSet<String>()

        fun add(host: String?, port: Int, timeoutMs: Int, source: String) {
            val h = host?.trim().orEmpty()
            if (h.isEmpty() || port !in 1..65535) return
            val key = "$h:$port"
            if (seen.add(key)) {
                out.add(EndpointCandidate(h, port, timeoutMs, source))
            }
        }

        // Always try wired USB adb-reverse first with a short timeout.
        add(USB_LOOPBACK_HOST, explicitPort, 350, "usb-reverse")

        if (!explicitHost.isNullOrBlank() && !isLoopback(explicitHost)) {
            add(explicitHost, explicitPort, 1200, "intent-lan")
        }
        if (!savedLanHost.isNullOrBlank() && !isLoopback(savedLanHost)) {
            add(savedLanHost, savedLanPort, 1200, "saved-lan")
        }
        return out
    }

    fun isLoopback(host: String): Boolean {
        val h = host.trim().lowercase()
        return h == "127.0.0.1" || h == "localhost" || h == "::1" || h == "[::1]"
    }

    /** Parse a v1 UDP beacon payload into [DiscoveredHost], returning null if invalid. */
    fun parseBeacon(payload: String, senderIp: String): DiscoveredHost? {
        val cleanIp = senderIp.trim().removePrefix("/")
        if (cleanIp.isEmpty() || isLoopback(cleanIp)) return null
        val tokens = payload.trim().split(Regex("\\s+"))
        if (tokens.isEmpty() || tokens[0] != BEACON_PREFIX) return null

        var port: Int? = null
        var hostname = "schorl-host"
        var mode = "mirror"
        var panels = 1
        for (i in 1 until tokens.size) {
            val kv = tokens[i].split('=', limit = 2)
            if (kv.size != 2) continue
            when (kv[0]) {
                "port" -> {
                    val parsed = kv[1].toIntOrNull() ?: return null
                    if (parsed !in 1..65535) return null
                    port = parsed
                }
                "host" -> if (kv[1].isNotEmpty()) hostname = kv[1]
                "mode" -> if (kv[1].isNotEmpty()) mode = kv[1]
                "panels" -> panels = kv[1].toIntOrNull() ?: return null
            }
        }
        val finalPort = port ?: return null
        return DiscoveredHost(
            host = cleanIp,
            port = finalPort,
            hostname = hostname,
            mode = mode,
            panels = panels
        )
    }

    /**
     * Send a LAN UDP discovery probe and listen for either a unicast reply or
     * the host's periodic 1 Hz broadcast beacon.
     */
    fun discoverHost(
        timeoutMs: Int = 1800,
        discoveryPort: Int = DISCOVERY_PORT
    ): DiscoveredHost? {
        var socket: DatagramSocket? = null
        return try {
            socket = try {
                DatagramSocket(null).apply {
                    reuseAddress = true
                    broadcast = true
                    bind(InetSocketAddress(discoveryPort))
                }
            } catch (_: Exception) {
                DatagramSocket().apply {
                    broadcast = true
                }
            }
            socket.soTimeout = 450

            val probeBytes = "$DISCOVER_MAGIC\n".toByteArray(Charsets.UTF_8)
            val bcastAddr = InetAddress.getByName("255.255.255.255")
            runCatching {
                socket.send(DatagramPacket(probeBytes, probeBytes.size, bcastAddr, discoveryPort))
            }

            val deadline = System.currentTimeMillis() + timeoutMs
            val recvBuf = ByteArray(512)
            while (System.currentTimeMillis() < deadline) {
                val packet = DatagramPacket(recvBuf, recvBuf.size)
                try {
                    socket.receive(packet)
                    val text = String(packet.data, packet.offset, packet.length, Charsets.UTF_8)
                    val ip = packet.address?.hostAddress.orEmpty()
                    val found = parseBeacon(text, ip)
                    if (found != null) {
                        Log.i(
                            TAG,
                            "Discovered Schorl LAN host ${found.hostname} at ${found.host}:${found.port} " +
                                "(mode=${found.mode}, panels=${found.panels})"
                        )
                        return found
                    }
                } catch (_: SocketTimeoutException) {
                    // Re-probe once mid-window in case initial broadcast packet dropped on Wi-Fi.
                    if (System.currentTimeMillis() + 600 < deadline) {
                        runCatching {
                            socket.send(DatagramPacket(probeBytes, probeBytes.size, bcastAddr, discoveryPort))
                        }
                    }
                }
            }
            null
        } catch (e: Exception) {
            Log.w(TAG, "LAN discovery failed: ${e.message}")
            null
        } finally {
            runCatching { socket?.close() }
        }
    }

    private const val TAG = "SchorlLanDiscovery"
}
