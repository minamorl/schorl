package dev.minamorl.schorl.quest

import android.app.Activity
import android.content.Context
import android.graphics.SurfaceTexture
import android.net.wifi.WifiManager
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.util.Log
import android.view.Surface
import android.view.WindowManager
import java.util.concurrent.atomic.AtomicBoolean

class MainActivity : Activity() {
    companion object {
        private const val TAG = "SchorlQuestActivity"
        private const val PREFS_NAME = "schorl_conn"
        private const val KEY_LAST_LAN_HOST = "last_lan_host"
        private const val KEY_LAST_LAN_PORT = "last_lan_port"

        init {
            System.loadLibrary("openxr_loader")
            System.loadLibrary("schorl_quest_xr")
        }
    }

    private var surfaceTexture: SurfaceTexture? = null
    private var decoderSurface: Surface? = null
    private var multicastLock: WifiManager.MulticastLock? = null
    private val frameAvailable = AtomicBoolean(false)

    private lateinit var decoder: AtlasVideoDecoder
    private lateinit var connection: HostConnection

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)

        val explicitHost = intent?.getStringExtra("host")?.trim()?.ifEmpty { null }
        val port = intent?.getIntExtra("port", SchorlProtocol.DEFAULT_PORT) ?: SchorlProtocol.DEFAULT_PORT
        val renderScale = intent?.getFloatExtra("render_scale", 1.25f) ?: 1.25f
        val prefs = getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)
        Log.i(
            TAG,
            "Starting Schorl Native XR (explicitHost=${explicitHost ?: "auto(usb->lan)"}, port=$port, renderScale=$renderScale)"
        )

        runCatching {
            val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as? WifiManager
            val lock = wifi?.createMulticastLock("schorl-lan-discovery")
            lock?.setReferenceCounted(false)
            lock?.acquire()
            multicastLock = lock
        }

        decoder = AtlasVideoDecoder(
            onSizeChanged = { w, h -> nativeNotifyVideoSize(w, h) },
            onRequestKeyframe = { if (::connection.isInitialized) connection.sendReqKeyframe() },
            onFrameRendered = { frameAvailable.set(true) }
        )

        connection = HostConnection(
            explicitHost = explicitHost,
            port = port,
            savedLanEndpointProvider = {
                val h = prefs.getString(KEY_LAST_LAN_HOST, null)
                val p = prefs.getInt(KEY_LAST_LAN_PORT, SchorlProtocol.DEFAULT_PORT)
                Pair(h, p)
            },
            onLanEndpointConnected = { h, p ->
                prefs.edit()
                    .putString(KEY_LAST_LAN_HOST, h)
                    .putInt(KEY_LAST_LAN_PORT, p)
                    .apply()
            },
            onVideoFrame = { frame -> decoder.offerFrame(frame) },
            onSceneLayout = { layout -> nativeUpdateSceneLayout(layout.count, layout.floatData, layout.intData) },
            onShaderSource = { shader -> nativePushShader(shader.shaderId, shader.glslSource) },
            onHostCursor = { cur -> nativeUpdateHostCursor(cur.windowId, cur.u, cur.v, cur.flags) },
            onDisconnected = { decoder.resetForReconnect() }
        )

        nativeStart(this, renderScale)
        connection.start()
    }

    override fun onResume() {
        super.onResume()
        nativeSetPaused(false)
    }

    override fun onPause() {
        nativeSetPaused(true)
        super.onPause()
    }

    override fun onDestroy() {
        connection.stop()
        decoder.close()
        nativeStop()
        runCatching {
            if (multicastLock?.isHeld == true) {
                multicastLock?.release()
            }
        }
        multicastLock = null
        runCatching { decoderSurface?.release() }
        runCatching { surfaceTexture?.release() }
        decoderSurface = null
        surfaceTexture = null
        super.onDestroy()
    }

    /** Called from C++ OpenXR GL thread once the external OES texture ID is created. */
    @Suppress("unused")
    fun onOesTextureReady(oesTexId: Int) {
        Log.i(TAG, "Creating SurfaceTexture bound to OES tex $oesTexId")
        val st = SurfaceTexture(oesTexId)
        st.setOnFrameAvailableListener({
            frameAvailable.set(true)
        }, Handler(Looper.getMainLooper()))
        val surf = Surface(st)
        surfaceTexture = st
        decoderSurface = surf
        decoder.setSurface(surf)
    }

    /** Called on the C++ OpenXR GL thread each frame; returns true iff a new video frame was latched. */
    @Suppress("unused")
    fun pollSurfaceTextureUpdate(stMatrix: FloatArray): Boolean {
        if (!frameAvailable.getAndSet(false)) return false
        val st = surfaceTexture ?: return false
        return try {
            st.updateTexImage()
            st.getTransformMatrix(stMatrix)
            true
        } catch (e: Exception) {
            Log.w(TAG, "updateTexImage failed: ${e.message}")
            false
        }
    }

    /** Called from C++ GL thread after compiling a hot-pushed fragment shader. */
    @Suppress("unused")
    fun onShaderStatus(shaderId: Int, ok: Boolean, log: String) {
        Log.i(TAG, "Shader #$shaderId compile ok=$ok ${if (log.isNotEmpty()) log else ""}")
        if (::connection.isInitialized) {
            connection.sendShaderStatus(shaderId, ok, log)
        }
    }

    /** Called from C++ OpenXR thread with current controller aim ray and buttons. */
    @Suppress("unused")
    fun onControllerState(
        hand: Int, buttons: Int,
        ox: Float, oy: Float, oz: Float,
        dx: Float, dy: Float, dz: Float,
        sx: Float, sy: Float,
        qx: Float, qy: Float, qz: Float, qw: Float
    ) {
        if (::connection.isInitialized) {
            connection.sendControllerState(hand, buttons, ox, oy, oz, dx, dy, dz, sx, sy, qx, qy, qz, qw)
        }
    }

    /** Called from C++ OpenXR thread at ~1 Hz with real presented display FPS. */
    @Suppress("unused")
    fun onClientTelemetry(displayFps: Float, gpuFrameMs: Float, activeShaderId: Int) {
        if (::connection.isInitialized) {
            val decodeFps = decoder.sampleDecodeFps()
            connection.sendTelemetry(displayFps, decodeFps, gpuFrameMs, decoder.totalDrops(), activeShaderId)
        }
    }

    /** Called from C++ OpenXR thread with current HMD head pose in STAGE/LOCAL space. */
    @Suppress("unused")
    fun onHeadPose(
        px: Float, py: Float, pz: Float,
        qx: Float, qy: Float, qz: Float, qw: Float
    ) {
        if (::connection.isInitialized) {
            connection.sendHeadPose(px, py, pz, qx, qy, qz, qw)
        }
    }

    private external fun nativeStart(activity: MainActivity, renderScale: Float)
    private external fun nativeStop()
    private external fun nativeSetPaused(paused: Boolean)
    private external fun nativeUpdateSceneLayout(count: Int, floatData: FloatArray, intData: IntArray)
    private external fun nativePushShader(shaderId: Int, glslSource: String)
    private external fun nativeNotifyVideoSize(width: Int, height: Int)
    private external fun nativeUpdateHostCursor(windowId: Int, u: Float, v: Float, flags: Int)
}
