// ==========================================================================
// IntifaceDeviceManager.kt -- Intiface / Buttplug output backend
//
// Mirrors how the Windows build works: Chloe Vibes -> Intiface -> toy.
// Connects to an Intiface Central server over the Buttplug v3 websocket
// protocol (default ws://127.0.0.1:12345, i.e. Intiface Central running on
// this same phone; a PC's LAN address works too), lists whatever toys
// Intiface supports, and sends vibration levels to the one the user picks.
// ==========================================================================

package com.ashairfoil.chloevibes.device

import android.content.Context
import android.os.Handler
import android.os.HandlerThread
import android.os.SystemClock
import android.util.Log
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.Response
import okhttp3.WebSocket
import okhttp3.WebSocketListener
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import kotlin.math.roundToInt

/** Buttplug spec v3 JSON message builders (field names are PascalCase on the wire). */
object ButtplugV3 {
    const val MESSAGE_VERSION = 3

    data class ScalarValue(val index: Int, val scalar: Double, val actuatorType: String)

    private fun wrap(type: String, body: JSONObject): String =
        JSONArray().put(JSONObject().put(type, body)).toString()

    fun requestServerInfo(id: Int, clientName: String): String = wrap(
        "RequestServerInfo",
        JSONObject().put("Id", id).put("ClientName", clientName).put("MessageVersion", MESSAGE_VERSION)
    )

    fun startScanning(id: Int): String = wrap("StartScanning", JSONObject().put("Id", id))
    fun stopScanning(id: Int): String = wrap("StopScanning", JSONObject().put("Id", id))
    fun requestDeviceList(id: Int): String = wrap("RequestDeviceList", JSONObject().put("Id", id))
    fun stopAllDevices(id: Int): String = wrap("StopAllDevices", JSONObject().put("Id", id))
    fun ping(id: Int): String = wrap("Ping", JSONObject().put("Id", id))

    fun stopDeviceCmd(id: Int, deviceIndex: Int): String =
        wrap("StopDeviceCmd", JSONObject().put("Id", id).put("DeviceIndex", deviceIndex))

    fun scalarCmd(id: Int, deviceIndex: Int, scalars: List<ScalarValue>): String {
        val array = JSONArray()
        for (s in scalars) {
            array.put(
                JSONObject()
                    .put("Index", s.index)
                    .put("Scalar", s.scalar)
                    .put("ActuatorType", s.actuatorType)
            )
        }
        return wrap(
            "ScalarCmd",
            JSONObject().put("Id", id).put("DeviceIndex", deviceIndex).put("Scalars", array)
        )
    }
}

class IntifaceDeviceManager(context: Context) : HapticDevice {

    private data class Actuator(val index: Int, val type: String)
    private data class IntifaceDevice(val index: Int, val name: String, val actuators: List<Actuator>)

    private val prefs = context.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    /** Server address, persisted. Must start with ws:// or wss://. */
    @Volatile
    var serverUrl: String = prefs.getString(PREF_URL, DEFAULT_URL) ?: DEFAULT_URL
        set(value) {
            field = value.trim()
            prefs.edit().putString(PREF_URL, field).apply()
        }

    /** Per-motor switches for two-motor toys. Motor 1 = first actuator, Motor 2 = the rest. */
    @Volatile
    var motor1Enabled: Boolean = prefs.getBoolean(PREF_MOTOR1, true)
        set(value) {
            field = value
            prefs.edit().putBoolean(PREF_MOTOR1, value).apply()
            resendLevels()
        }

    @Volatile
    var motor2Enabled: Boolean = prefs.getBoolean(PREF_MOTOR2, true)
        set(value) {
            field = value
            prefs.edit().putBoolean(PREF_MOTOR2, value).apply()
            resendLevels()
        }

    @Volatile
    override var connectionState: ConnectionState = ConnectionState.Disconnected
        private set

    @Volatile
    override var connectedDeviceName: String? = null
        private set

    override val isDualMotor: Boolean
        get() = (selected?.actuators?.size ?: 0) >= 2

    override var onDeviceDiscovered: ((BleDeviceInfo) -> Unit)? = null
    override var onConnectionStateChanged: ((ConnectionState) -> Unit)? = null

    /** Human-readable status / error line for the UI (null clears it). */
    @Volatile
    var onStatusMessage: ((String?) -> Unit)? = null

    private val client = OkHttpClient.Builder()
        .connectTimeout(5, TimeUnit.SECONDS)
        .readTimeout(0, TimeUnit.MILLISECONDS)
        .pingInterval(15, TimeUnit.SECONDS)
        .build()

    private val worker = HandlerThread("IntifaceOut").apply { start() }
    private val workerHandler = Handler(worker.looper)

    private val lock = Any()
    private val messageId = AtomicInteger(2) // 1 is reserved for the handshake

    // --- guarded by lock ---
    private var socket: WebSocket? = null
    private var socketEpoch = 0
    private var handshakeDone = false
    private val devices = LinkedHashMap<Int, IntifaceDevice>()
    @Volatile
    private var selected: IntifaceDevice? = null
    private var pending1 = 0f
    private var pending2 = 0f
    private var hasPending = false
    private var flushScheduled = false
    private var lastSent1 = -1
    private var lastSent2 = -1
    private var lastSendMs = 0L
    private var pingRunnable: Runnable? = null

    private fun nextId(): Int = messageId.getAndUpdate { if (it >= Int.MAX_VALUE - 1) 2 else it + 1 }

    private fun postStatus(message: String?) {
        onStatusMessage?.invoke(message)
    }

    // -----------------------------------------------------------------------
    // Scan / connect
    // -----------------------------------------------------------------------

    /**
     * "Scan" in Intiface mode: open the websocket to the server if needed,
     * then ask Intiface to scan and list its devices.
     */
    override fun startScan(): Boolean = synchronized(lock) {
        val ws = socket
        if (ws == null) {
            openSocketLocked()
        } else {
            if (handshakeDone) {
                ws.send(ButtplugV3.requestDeviceList(nextId()))
                ws.send(ButtplugV3.startScanning(nextId()))
            }
            true
        }
    }

    override fun stopScan() {
        synchronized(lock) {
            if (handshakeDone) socket?.send(ButtplugV3.stopScanning(nextId()))
        }
    }

    override fun getDiscoveredDevices(): List<BleDeviceInfo> = synchronized(lock) {
        devices.values.map { it.toInfo() }
    }

    /** [address] is the Intiface device index as a string. */
    override fun connect(address: String): Boolean {
        val index = address.toIntOrNull() ?: return false
        val device = synchronized(lock) {
            val found = devices[index]
            val ws = socket
            if (found == null || ws == null) {
                null
            } else {
                selected = found
                connectedDeviceName = found.name
                connectionState = ConnectionState.Ready
                resetOutputLocked()
                if (handshakeDone) ws.send(ButtplugV3.stopScanning(nextId()))
                found
            }
        } ?: return false
        postStatus("Using ${device.name} via Intiface")
        onConnectionStateChanged?.invoke(ConnectionState.Ready)
        return true
    }

    override fun disconnect() {
        val ws = synchronized(lock) {
            val current = socket
            if (current != null) {
                selected?.let { current.send(ButtplugV3.stopDeviceCmd(nextId(), it.index)) }
                current.send(ButtplugV3.stopAllDevices(nextId()))
            }
            teardownLocked()
            current
        }
        ws?.close(1000, "client disconnect")
        postStatus(null)
        onConnectionStateChanged?.invoke(ConnectionState.Disconnected)
    }

    private fun openSocketLocked(): Boolean {
        val url = serverUrl
        if (!(url.startsWith("ws://") || url.startsWith("wss://"))) {
            postStatus("Address must start with ws:// (example: ws://127.0.0.1:12345)")
            return false
        }
        val request = try {
            Request.Builder().url(url).build()
        } catch (e: IllegalArgumentException) {
            postStatus("Invalid address: $url")
            return false
        }
        socketEpoch++
        handshakeDone = false
        devices.clear()
        selected = null
        connectionState = ConnectionState.Connecting
        postStatus("Connecting to $url ...")
        socket = client.newWebSocket(request, Listener(socketEpoch))
        return true
    }

    /** Reset all state to "no socket, no device". Caller holds [lock]. */
    private fun teardownLocked() {
        socketEpoch++ // makes any late callbacks from the old socket stale
        socket = null
        handshakeDone = false
        devices.clear()
        selected = null
        connectedDeviceName = null
        connectionState = ConnectionState.Disconnected
        resetOutputLocked()
        pingRunnable?.let { workerHandler.removeCallbacks(it) }
        pingRunnable = null
    }

    private fun resetOutputLocked() {
        hasPending = false
        pending1 = 0f
        pending2 = 0f
        lastSent1 = -1
        lastSent2 = -1
    }

    private fun handleSocketGone(epoch: Int, message: String) {
        synchronized(lock) {
            if (epoch != socketEpoch) return
            teardownLocked()
        }
        postStatus(message)
        onConnectionStateChanged?.invoke(ConnectionState.Disconnected)
    }

    // -----------------------------------------------------------------------
    // Incoming messages
    // -----------------------------------------------------------------------

    private inner class Listener(private val epoch: Int) : WebSocketListener() {
        override fun onOpen(webSocket: WebSocket, response: Response) {
            synchronized(lock) {
                if (epoch != socketEpoch) {
                    webSocket.close(1000, null)
                    return
                }
            }
            webSocket.send(ButtplugV3.requestServerInfo(1, CLIENT_NAME))
        }

        override fun onMessage(webSocket: WebSocket, text: String) {
            synchronized(lock) { if (epoch != socketEpoch) return }
            handleMessage(webSocket, epoch, text)
        }

        override fun onClosing(webSocket: WebSocket, code: Int, reason: String) {
            webSocket.close(1000, null)
        }

        override fun onClosed(webSocket: WebSocket, code: Int, reason: String) {
            handleSocketGone(epoch, "Intiface closed the connection")
        }

        override fun onFailure(webSocket: WebSocket, t: Throwable, response: Response?) {
            Log.w(TAG, "Intiface socket failure", t)
            handleSocketGone(
                epoch,
                "Can't reach Intiface at $serverUrl (${t.message ?: t.javaClass.simpleName}). " +
                    "Open Intiface Central and press Start Server."
            )
        }
    }

    private fun handleMessage(webSocket: WebSocket, epoch: Int, text: String) {
        val array = try {
            JSONArray(text)
        } catch (e: JSONException) {
            Log.w(TAG, "Unparseable Buttplug message: $text")
            return
        }
        for (i in 0 until array.length()) {
            val envelope = array.optJSONObject(i) ?: continue
            val type = envelope.keys().asSequence().firstOrNull() ?: continue
            val body = envelope.optJSONObject(type) ?: continue
            when (type) {
                "ServerInfo" -> onServerInfo(webSocket, epoch, body)
                "DeviceList" -> {
                    val list = body.optJSONArray("Devices") ?: JSONArray()
                    for (d in 0 until list.length()) {
                        list.optJSONObject(d)?.let { addDevice(it) }
                    }
                }
                "DeviceAdded" -> addDevice(body)
                "DeviceRemoved" -> removeDevice(body.optInt("DeviceIndex", -1))
                "Error" -> {
                    val msg = body.optString("ErrorMessage", "unknown error")
                    Log.w(TAG, "Intiface error: $msg")
                    val inHandshake = synchronized(lock) { !handshakeDone }
                    if (inHandshake) {
                        webSocket.cancel()
                        handleSocketGone(epoch, "Intiface rejected the connection: $msg")
                    }
                }
                else -> Unit // Ok, ScanningFinished, etc.
            }
        }
    }

    private fun onServerInfo(webSocket: WebSocket, epoch: Int, body: JSONObject) {
        val maxPingMs = body.optLong("MaxPingTime", 0L)
        synchronized(lock) {
            handshakeDone = true
            if (connectionState == ConnectionState.Connecting) {
                connectionState = ConnectionState.Disconnected // connected to server, no toy chosen yet
            }
        }
        if (maxPingMs > 0) startPing(webSocket, epoch, maxPingMs)
        postStatus("Connected to Intiface. Scanning for toys ...")
        webSocket.send(ButtplugV3.requestDeviceList(nextId()))
        webSocket.send(ButtplugV3.startScanning(nextId()))
    }

    private fun startPing(webSocket: WebSocket, epoch: Int, maxPingMs: Long) {
        val interval = (maxPingMs / 2).coerceAtLeast(100L)
        val runnable = object : Runnable {
            override fun run() {
                synchronized(lock) { if (epoch != socketEpoch) return }
                webSocket.send(ButtplugV3.ping(nextId()))
                workerHandler.postDelayed(this, interval)
            }
        }
        synchronized(lock) { pingRunnable = runnable }
        workerHandler.postDelayed(runnable, interval)
    }

    private fun parseDevice(obj: JSONObject): IntifaceDevice? {
        val index = obj.optInt("DeviceIndex", -1)
        if (index < 0) return null
        val name = obj.optString("DeviceDisplayName").ifEmpty {
            obj.optString("DeviceName", "Device $index")
        }
        val scalarCmd = obj.optJSONObject("DeviceMessages")?.optJSONArray("ScalarCmd") ?: return null
        val actuators = ArrayList<Actuator>()
        for (i in 0 until scalarCmd.length()) {
            val type = scalarCmd.optJSONObject(i)?.optString("ActuatorType").orEmpty()
            if (type == "Vibrate" || type == "Oscillate") actuators.add(Actuator(i, type))
        }
        if (actuators.isEmpty()) return null
        return IntifaceDevice(index, name, actuators)
    }

    private fun addDevice(obj: JSONObject) {
        val device = parseDevice(obj) ?: return
        synchronized(lock) {
            devices[device.index] = device
            if (selected?.index == device.index) selected = device
        }
        onDeviceDiscovered?.invoke(device.toInfo())
    }

    private fun removeDevice(index: Int) {
        var lostSelected = false
        synchronized(lock) {
            devices.remove(index)
            if (selected?.index == index) {
                selected = null
                connectedDeviceName = null
                connectionState = ConnectionState.Disconnected
                resetOutputLocked()
                lostSelected = true
            }
        }
        if (lostSelected) {
            postStatus("Toy disconnected from Intiface")
            onConnectionStateChanged?.invoke(ConnectionState.Disconnected)
        }
    }

    private fun IntifaceDevice.toInfo() = BleDeviceInfo(
        name = name,
        address = index.toString(),
        rssi = 0,
        isLovense = false
    )

    // -----------------------------------------------------------------------
    // Output
    // -----------------------------------------------------------------------

    override fun setIntensity(level: Float) = queueOutput(level, level)

    override fun setDualIntensity(motor1: Float, motor2: Float) = queueOutput(motor1, motor2)

    private fun queueOutput(motor1: Float, motor2: Float) {
        synchronized(lock) {
            if (connectionState != ConnectionState.Ready || selected == null) return
            pending1 = motor1.coerceIn(0f, 1f)
            pending2 = motor2.coerceIn(0f, 1f)
            hasPending = true
            if (!flushScheduled) {
                flushScheduled = true
                workerHandler.post(flushRunnable)
            }
        }
    }

    private val flushRunnable = Runnable { flush() }

    /** Re-send the current levels right away (used when a motor switch changes). */
    private fun resendLevels() {
        synchronized(lock) {
            lastSent1 = -1
            lastSent2 = -1
            if (connectionState != ConnectionState.Ready || selected == null) return
            hasPending = true
            if (!flushScheduled) {
                flushScheduled = true
                workerHandler.post(flushRunnable)
            }
        }
    }

    /** Sends the newest pending level, at most one command per [MIN_SEND_INTERVAL_MS]. */
    private fun flush() {
        synchronized(lock) {
            flushScheduled = false
            if (!hasPending) return
            val device = selected
            val ws = socket
            if (device == null || ws == null || connectionState != ConnectionState.Ready) {
                hasPending = false
                return
            }
            val now = SystemClock.elapsedRealtime()
            val goingToZero = pending1 <= 0f && pending2 <= 0f
            val wait = if (goingToZero) 0L else MIN_SEND_INTERVAL_MS - (now - lastSendMs)
            if (wait > 0) {
                flushScheduled = true
                workerHandler.postDelayed(flushRunnable, wait)
                return
            }
            val q1 = if (motor1Enabled) (pending1 * 100f).roundToInt() else 0
            val q2 = if (motor2Enabled) (pending2 * 100f).roundToInt() else 0
            hasPending = false
            if (q1 == lastSent1 && q2 == lastSent2) return
            lastSent1 = q1
            lastSent2 = q2
            lastSendMs = now
            val scalars = device.actuators.mapIndexed { i, actuator ->
                ButtplugV3.ScalarValue(
                    index = actuator.index,
                    scalar = (if (i == 0) q1 else q2) / 100.0,
                    actuatorType = actuator.type
                )
            }
            ws.send(ButtplugV3.scalarCmd(nextId(), device.index, scalars))
        }
    }

    /** Immediate stop: drops any queued level and sends StopDeviceCmd now. */
    override fun stopMotors() {
        synchronized(lock) {
            hasPending = false
            pending1 = 0f
            pending2 = 0f
            lastSent1 = 0
            lastSent2 = 0
            val device = selected
            val ws = socket
            if (device != null && ws != null) {
                ws.send(ButtplugV3.stopDeviceCmd(nextId(), device.index))
            }
        }
    }

    private companion object {
        const val TAG = "ChloeVibes-Intiface"
        const val CLIENT_NAME = "Vewan Vibezz Android"
        const val DEFAULT_URL = "ws://127.0.0.1:12345"
        const val PREFS_NAME = "chloevibes_intiface"
        const val PREF_URL = "server_url"
        const val PREF_MOTOR1 = "motor1_enabled"
        const val PREF_MOTOR2 = "motor2_enabled"
        const val MIN_SEND_INTERVAL_MS = 25L
    }
}
