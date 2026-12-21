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
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLSocket

/**
 * Resilient single-TCP connection to the Linux `schorl-native` host with
 * seamless USB (`127.0.0.1:27189` via `adb reverse`) <-> Wi-Fi LAN automatic
 * fallback and UDP beacon discovery.
 */
class HostConnection(
    private val explicitHost: String?,
    private val port: Int,
    private val savedLanEndpointProvider: () -> Pair<String?, Int>,
    private val onLanEndpointConnected: (host: String, port: Int) -> Unit,
    private val onVideoFrame: (SchorlProtocol.VideoFrameMsg) -> Unit,
    private val onSceneLayout: (SchorlProtocol.SceneLayoutMsg) -> Unit,
    private val onShaderSource: (SchorlProtocol.ShaderSourceMsg) -> Unit,
    private val onHostCursor: (SchorlProtocol.HostCursorMsg) -> Unit,
    private val onDisconnected: () -> Unit,
    private val lanTls: () -> SSLContext?,
    private val discoverLanHost: () -> LanHostDiscovery.DiscoveredHost? = {
        LanHostDiscovery.discoverHost()
    }
) {
    private val running = AtomicBoolean(false)
    private class Outbound(val target: DataOutputStream, val send: (DataOutputStream) -> Unit)
    private val outbound = LinkedBlockingQueue<Outbound>(64)
    private val socketLock = Any()
    @Volatile
    private var activeSocket: Socket? = null
    private var connectingSocket: Socket? = null
    @Volatile
    private var streaming = false
    @Volatile
    private var epoch = 0L
    private var readerThread: Thread? = null
    private var writerThread: Thread? = null

    fun start() {
        if (!running.compareAndSet(false, true)) return
        readerThread = Thread(::readLoop, "schorl-net-read").apply { isDaemon = true; start() }
        writerThread = Thread(::writeLoop, "schorl-net-write").apply { isDaemon = true; start() }
    }

    fun stop() {
        if (!running.compareAndSet(true, false)) return
        setStreamingAllowed(false)
        readerThread?.interrupt()
        writerThread?.interrupt()
    }

    fun setStreamingAllowed(allowed: Boolean) {
        val close = synchronized(socketLock) {
            if (streaming == allowed) return
            epoch++
            streaming = allowed
            if (allowed) return
            activeOut = null
            outbound.clear()
            listOfNotNull(activeSocket, connectingSocket).also {
                activeSocket = null
                connectingSocket = null
            }
        }
        close.forEach { runCatching { it.close() } }
    }

    private fun current(connectionEpoch: Long): Boolean = running.get() && streaming && epoch == connectionEpoch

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
        qx: Float, qy: Float, qz: Float, qw: Float,
        poseFlags: Int = 0
    ) {
        if (outbound.remainingCapacity() < 8) return
        enqueue { out ->
            SchorlProtocol.writeControllerState(
                out, hand, buttons, ox, oy, oz, dx, dy, dz, sx, sy, qx, qy, qz, qw, poseFlags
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
        val target = activeOut ?: return
        outbound.offer(Outbound(target, task))
    }

    @Volatile
    private var activeOut: DataOutputStream? = null

    private fun tryConnectCandidate(
        candidate: LanHostDiscovery.EndpointCandidate,
        connectionEpoch: Long,
        tls: SSLContext?
    ): Socket? {
        val usb = candidate.source == "usb-reverse" && candidate.host == LanHostDiscovery.USB_LOOPBACK_HOST
        if (!usb && tls == null) return null
        var socket: Socket? = null
        var raw: Socket? = null
        return try {
            Log.i(
                TAG,
                "Trying schorl-native at ${candidate.host}:${candidate.port} (${candidate.source}) ..."
            )
            val transport = Socket()
            raw = transport
            socket = transport
            synchronized(socketLock) {
                if (!current(connectionEpoch)) {
                    transport.close()
                    return null
                }
                connectingSocket = transport
            }
            transport.tcpNoDelay = true
            transport.keepAlive = true
            runCatching { transport.receiveBufferSize = 512 * 1024 }
            transport.connect(
                InetSocketAddress(candidate.host, candidate.port),
                candidate.connectTimeoutMs
            )
            if (usb) {
                check(transport.inetAddress.isLoopbackAddress)
            } else {
                val secure = checkNotNull(tls).socketFactory.createSocket(
                    transport, candidate.host, candidate.port, true
                ) as SSLSocket
                socket = secure
                secure.enabledProtocols = arrayOf("TLSv1.3")
                secure.sslParameters = secure.sslParameters.apply { endpointIdentificationAlgorithm = "HTTPS" }
                secure.soTimeout = 3000
                secure.startHandshake()
                secure.soTimeout = 0
            }
            socket
        } catch (e: Exception) {
            runCatching { socket?.close() }
            if (running.get()) {
                Log.d(
                    TAG,
                    "Candidate ${candidate.host}:${candidate.port} (${candidate.source}) unreachable: ${e.message}"
                )
            }
            null
        } finally {
            synchronized(socketLock) {
                if (connectingSocket === raw) connectingSocket = null
            }
        }
    }

    private fun connectSeamless(connectionEpoch: Long): Pair<Socket, LanHostDiscovery.EndpointCandidate>? {
        val tls by lazy { runCatching(lanTls).getOrNull() }
        val (savedHost, savedPort) = savedLanEndpointProvider()
        val initial = LanHostDiscovery.buildInitialCandidates(
            explicitHost = explicitHost,
            explicitPort = port,
            savedLanHost = savedHost,
            savedLanPort = savedPort
        )
        for (candidate in initial) {
            if (!current(connectionEpoch)) return null
            val sock = tryConnectCandidate(candidate, connectionEpoch, if (candidate.source == "usb-reverse") null else tls)
            if (sock != null) {
                return Pair(sock, candidate)
            }
        }
        if (!current(connectionEpoch) || tls == null) return null

        // USB wired and known LAN hosts unavailable -> discover Linux host via UDP beacon.
        val discovered = discoverLanHost() ?: return null
        val discCandidate = LanHostDiscovery.EndpointCandidate(
            host = discovered.host,
            port = discovered.port,
            connectTimeoutMs = 1500,
            source = "udp-discovery(${discovered.hostname})"
        )
        val sock = tryConnectCandidate(discCandidate, connectionEpoch, tls) ?: return null
        return Pair(sock, discCandidate)
    }

    private fun readLoop() {
        while (running.get()) {
            var socket: Socket? = null
            var published = false
            try {
                val connectionEpoch = epoch
                val connected = if (current(connectionEpoch)) connectSeamless(connectionEpoch) else null
                if (connected == null) {
                    if (running.get()) {
                        Thread.sleep(600)
                    }
                    continue
                }
                socket = connected.first
                val chosen = connected.second
                val output = DataOutputStream(BufferedOutputStream(socket.getOutputStream(), 16 * 1024))
                synchronized(socketLock) {
                    if (current(connectionEpoch)) {
                        activeSocket = socket
                        activeOut = output
                        published = true
                    }
                }
                if (!published) continue
                val input = DataInputStream(BufferedInputStream(socket.getInputStream(), 256 * 1024))
                Log.i(TAG, "Connected to schorl-native at ${chosen.host}:${chosen.port} via ${chosen.source}")
                if (!LanHostDiscovery.isLoopback(chosen.host)) {
                    runCatching { onLanEndpointConnected(chosen.host, chosen.port) }
                }
                sendReqKeyframe()

                while (current(connectionEpoch)) {
                    val msg = SchorlProtocol.readHostMessage(input)
                    if (!current(connectionEpoch)) break
                    when (msg) {
                        is SchorlProtocol.HostMessage.Video -> onVideoFrame(msg.msg)
                        is SchorlProtocol.HostMessage.Layout -> onSceneLayout(msg.msg)
                        is SchorlProtocol.HostMessage.Shader -> onShaderSource(msg.msg)
                        is SchorlProtocol.HostMessage.Cursor -> onHostCursor(msg.msg)
                    }
                }
            } catch (_: InterruptedException) {
                break
            } catch (e: Exception) {
                if (running.get()) {
                    Log.w(TAG, "Host connection closed/failed: ${e.message}")
                }
            } finally {
                synchronized(socketLock) {
                    if (activeSocket === socket) {
                        activeOut = null
                        activeSocket = null
                    }
                }
                runCatching { socket?.close() }
                if (published) onDisconnected()
            }

            if (running.get()) {
                try {
                    Thread.sleep(600)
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
                val socket = synchronized(socketLock) {
                    if (activeOut === task.target) activeSocket else null
                } ?: continue
                try {
                    task.send(task.target)
                } catch (e: Exception) {
                    Log.w(TAG, "Outbound write failed: ${e.message}")
                    runCatching { socket.close() }
                }
            } catch (_: InterruptedException) {
                break
            }
        }
    }

    companion object {
        private const val TAG = "SchorlHostConn"
    }
}
