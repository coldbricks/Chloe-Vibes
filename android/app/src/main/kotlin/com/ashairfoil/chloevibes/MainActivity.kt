// ==========================================================================
// MainActivity.kt -- Main Activity
//
// Handles runtime permissions (BLE + audio), wires the signal processing
// pipeline to the UI and BLE device manager.
// ==========================================================================

package com.ashairfoil.chloevibes

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.media.projection.MediaProjectionConfig
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.view.WindowManager
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.mutableStateListOf
import androidx.core.content.ContextCompat
import com.ashairfoil.chloevibes.audio.AudioCaptureManager
import com.ashairfoil.chloevibes.audio.AudioSourceMode
import com.ashairfoil.chloevibes.audio.AutoLockState
import com.ashairfoil.chloevibes.audio.EnvelopeState
import com.ashairfoil.chloevibes.audio.NUM_BANDS
import com.ashairfoil.chloevibes.audio.SyncMetronome
import com.ashairfoil.chloevibes.audio.findPreset
import com.ashairfoil.chloevibes.device.BleDeviceInfo
import com.ashairfoil.chloevibes.device.BleDeviceManager
import com.ashairfoil.chloevibes.ui.ChloeVibesTheme
import com.ashairfoil.chloevibes.ui.MainScreen
import com.ashairfoil.chloevibes.ui.MainScreenState

class MainActivity : ComponentActivity() {

    private lateinit var chloeVibesApplication: ChloeVibesApplication
    private lateinit var audioCaptureManager: AudioCaptureManager
    private lateinit var bleDeviceManager: BleDeviceManager
    private val uiState = MainScreenState()
    private val handler = Handler(Looper.getMainLooper())
    private val discoveredDevices = mutableStateListOf<BleDeviceInfo>()
    private var requiresPlaybackCapture = false
    private var pendingAutoLockAfterStart = false
    private var pendingMetronomeAfterStart = false
    private val metronome = SyncMetronome()
    /** The metronome started the listening itself, so its end is the end of that too. */
    private var metronomeStartedCapture = false
    /** Other players pause while the metronome runs and go on after it. */
    private val metronomeFocus by lazy {
        AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(AudioAttributes.USAGE_MEDIA)
                    .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                    .build()
            )
            .setOnAudioFocusChangeListener({ change -> if (change < 0) stopMetronome() }, handler)
            .build()
    }
    private var pendingConnectAddress: String? = null

    // UI update runnable (~30Hz)
    private val uiUpdateRunnable = object : Runnable {
        override fun run() {
            if (metronome.isPlaying && !audioCaptureManager.isRunning) stopMetronome()
            uiState.metronomeOn = metronome.isPlaying
            uiState.soundRoute = chloeVibesApplication.soundRoute
            uiState.toyLaterMs = chloeVibesApplication.toyLaterMs
            uiState.isCapturing = audioCaptureManager.isRunning
            uiState.hasRecentAudio = audioCaptureManager.hasRecentInput
            uiState.captureStatus = audioCaptureManager.captureStatus
            applyKeepScreenOn(uiState.isCapturing)
            val supervisor = audioCaptureManager.autoLock
            val nowMs = SystemClock.elapsedRealtime().toFloat()
            uiState.autoLockState = supervisor.state
            uiState.autoLockReport = supervisor.reportLine()
            uiState.autoLockCanRevert = supervisor.canRevert()
            uiState.autoLockButtonLabel = supervisor.buttonLabel(nowMs)

            if (audioCaptureManager.isRunning) {
                val state = audioCaptureManager.state
                uiState.currentOutput = state.lastFinalOutput
                uiState.detectedBpm = if (state.beatDetector.tempoConfidence > 0.6f && state.beatDetector.tempoIntervalMs > 0f) 60_000f / state.beatDetector.tempoIntervalMs else 0f
                uiState.gateOpen = state.lastGateOpen
                uiState.envelopeState = state.lastEnvelopeState
                uiState.bandEnergies = state.lastSpectralData.bandEnergies.copyOf()
                uiState.climaxPhase = state.lastClimaxPhase
                uiState.traceFrames = state.trace.copyTo(uiState.traceLevels, uiState.traceHits)

                if (!metronome.isPlaying && (supervisor.isLocked() || supervisor.state is AutoLockState.Listening)) {
                    if (supervisor.isLocked()) {
                        uiState.selectedPresetName = "Auto Boom"
                    }
                    uiState.syncFromParams(audioCaptureManager.currentParams)
                }
            } else {
                uiState.currentOutput = 0f
                uiState.detectedBpm = 0f
                uiState.climaxPhase = 0f
            }
            handler.postDelayed(this, 33) // ~30Hz UI updates
        }
    }

    // Permission launcher
    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { permissions ->
        val audioGranted = permissions[Manifest.permission.RECORD_AUDIO] == true ||
            ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) ==
            PackageManager.PERMISSION_GRANTED
        if (audioGranted) {
            beginSelectedCapture()
        } else {
            forgetPendingStart()
        }
    }

    private val mediaProjectionLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            syncParamsToCapture()
            AudioCaptureService.startMediaProjectionCapture(this, result.resultCode, data)
        } else {
            forgetPendingStart()
            uiState.safetyMessage = "Grant audio capture permission to hear VLC, Poweramp, or Browser."
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        requiresPlaybackCapture = WindowPresentationPolicy.requiresPlaybackCaptureForSystemAudio(
            packageManager::hasSystemFeature
        )
        if (WindowPresentationPolicy.prefersLandscape(packageManager::hasSystemFeature)) {
            requestedOrientation = ActivityInfo.SCREEN_ORIENTATION_LANDSCAPE
        }

        chloeVibesApplication = application as ChloeVibesApplication
        audioCaptureManager = chloeVibesApplication.audioCaptureManager
        uiState.audioSource = audioCaptureManager.sourceMode
        bleDeviceManager = chloeVibesApplication.bleDeviceManager
        uiState.connectionState = bleDeviceManager.connectionState
        uiState.connectedDeviceName = bleDeviceManager.connectedDeviceName
        uiState.rememberedDeviceAddress = bleDeviceManager.rememberedDeviceAddress
        uiState.rememberedDeviceName = bleDeviceManager.rememberedDeviceName
        uiState.batteryLevel = bleDeviceManager.batteryLevel
        discoveredDevices.addAll(bleDeviceManager.getDiscoveredDevices())

        // Wire BLE callbacks
        bleDeviceManager.onDeviceDiscovered = { device ->
            handler.post {
                // Replace-or-add so late-arriving names and fresher RSSI
                // readings update the entry instead of being dropped.
                val index = discoveredDevices.indexOfFirst { it.address == device.address }
                if (index >= 0) {
                    discoveredDevices[index] = device
                } else {
                    discoveredDevices.add(device)
                }
            }
        }
        bleDeviceManager.onConnectionStateChanged = { state ->
            handler.post {
                uiState.connectionState = state
                uiState.connectedDeviceName = bleDeviceManager.connectedDeviceName
                uiState.rememberedDeviceAddress = bleDeviceManager.rememberedDeviceAddress
                uiState.rememberedDeviceName = bleDeviceManager.rememberedDeviceName
            }
        }
        bleDeviceManager.onBatteryUpdate = { level ->
            handler.post { uiState.batteryLevel = level }
        }
        // Dead-man / emergency-stop surface (Application → UI).
        chloeVibesApplication.onSafetyStateChanged = { safety ->
            handler.post {
                uiState.watchdogTripped = safety.watchdogTripped
                uiState.safetyMessage = safety.message
                if (safety.motorsForcedZero) {
                    uiState.isCapturing = audioCaptureManager.isRunning
                    uiState.currentOutput = 0f
                    uiState.gateOpen = false
                    uiState.envelopeState = EnvelopeState.Idle
                    uiState.bandEnergies = FloatArray(NUM_BANDS)
                }
            }
        }
        // Restore sticky banner if Activity was recreated mid-trip.
        chloeVibesApplication.currentSafetyUiState().let { safety ->
            uiState.watchdogTripped = safety.watchdogTripped
            uiState.safetyMessage = safety.message
        }
        chloeVibesApplication.onCaptureStateChanged = { capturing ->
            uiState.isCapturing = capturing
            if (capturing) {
                uiState.watchdogTripped = false
                uiState.safetyMessage = null
                runPendingStart()
            } else {
                forgetPendingStart()
                val safety = chloeVibesApplication.currentSafetyUiState()
                uiState.watchdogTripped = safety.watchdogTripped
                uiState.safetyMessage = safety.message
            }
            applyKeepScreenOn(capturing)
        }

        // Apply default preset
        val defaultPreset = findPreset("Bass Drum")
        if (defaultPreset != null) {
            uiState.applyPreset(defaultPreset)
            audioCaptureManager.applyPreset(defaultPreset)
        }

        // UI update loop starts in onStart so it pauses while backgrounded.
        setContent {
            ChloeVibesTheme {
                MainScreen(
                    state = uiState,
                    onPresetSelected = { preset ->
                        // A gain that only FIND BOOM set goes with its lock.
                        val lock = audioCaptureManager.autoLock
                        if (lock.isLocked()) uiState.outputGain = lock.gainBeforeLock
                        uiState.applyPreset(preset)
                        audioCaptureManager.applyPreset(preset)
                        syncParamsToCapture()
                    },
                    onStartCapture = { requestPermissionsAndStart() },
                    onStopCapture = { stopCapture() },
                    onStopAll = { emergencyStopAll() },
                    onScanDevices = { scanForDevices() },
                    onConnectDevice = { address -> connectToDevice(address) },
                    onDisconnectDevice = {
                        chloeVibesApplication.disarmCompanion()
                        bleDeviceManager.disconnect()
                    },
                    onClimaxReset = {
                        audioCaptureManager.requestClimaxReset()
                        uiState.climaxPhase = 0f
                    },
                    discoveredDevices = discoveredDevices,
                    onToyLaterChange = { ms ->
                        chloeVibesApplication.setToyLater(ms)
                        uiState.toyLaterMs = chloeVibesApplication.toyLaterMs
                    },
                    onMetronomeClick = {
                        if (metronome.isPlaying) {
                            stopMetronome()
                        } else if (uiState.isCapturing) {
                            startMetronome()
                        } else {
                            pendingMetronomeAfterStart = true
                            requestPermissionsAndStart()
                        }
                    },
                    onAutoLockClick = {
                        // FIND BOOM listens to the music, never to the boop.
                        if (metronome.isPlaying) stopMetronome()
                        if (!uiState.isCapturing) {
                            pendingAutoLockAfterStart = true
                            requestPermissionsAndStart()
                        } else {
                            audioCaptureManager.onAutoLockButton()
                        }
                    },
                    onAutoLockRevert = {
                        audioCaptureManager.revertAutoLock()
                        uiState.syncFromParams(audioCaptureManager.currentParams)
                    },
                    onAutoLockKeep = {
                        audioCaptureManager.keepAutoLock()
                    },
                    onParameterChanged = { syncParamsToCapture() }
                )
            }
        }
    }

    override fun onStart() {
        super.onStart()
        // Signal processing and BLE keep running while backgrounded; only the
        // 30Hz UI mirror pauses, since there is nothing on screen to feed.
        handler.removeCallbacks(uiUpdateRunnable)
        handler.post(uiUpdateRunnable)
    }

    override fun onStop() {
        handler.removeCallbacks(uiUpdateRunnable)
        stopMetronome()
        super.onStop()
    }

    override fun onDestroy() {
        handler.removeCallbacks(uiUpdateRunnable)
        bleDeviceManager.onDeviceDiscovered = null
        bleDeviceManager.onConnectionStateChanged = null
        bleDeviceManager.onBatteryUpdate = null
        chloeVibesApplication.onSafetyStateChanged = null
        chloeVibesApplication.onCaptureStateChanged = null
        if (isFinishing) chloeVibesApplication.disconnectIfNoCompanionSession()
        super.onDestroy()
    }

    // -----------------------------------------------------------------------
    // Audio capture
    // -----------------------------------------------------------------------

    private fun requestPermissionsAndStart() {
        val needed = mutableListOf<String>()

        if (ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            needed.add(Manifest.permission.RECORD_AUDIO)
        }

        if (needed.isEmpty()) {
            beginSelectedCapture()
        } else {
            permissionLauncher.launch(needed.toTypedArray())
        }
    }

    private fun beginSelectedCapture() {
        syncParamsToCapture()
        if (uiState.audioSource == AudioSourceMode.SystemAudio &&
            requiresPlaybackCapture &&
            Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q
        ) {
            val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as? MediaProjectionManager
            if (mgr != null) {
                try {
                    val captureIntent = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                        mgr.createScreenCaptureIntent(MediaProjectionConfig.createConfigForDefaultDisplay())
                    } else {
                        mgr.createScreenCaptureIntent()
                    }
                    mediaProjectionLauncher.launch(captureIntent)
                    return
                } catch (_: Exception) {
                    // Fall through to standard capture path if projection intent unavailable.
                }
            }
        }
        if (uiState.audioSource == AudioSourceMode.Microphone) {
            try {
                AudioCaptureService.startMicrophoneCapture(this)
                return
            } catch (_: Exception) {
                // Fall back to in-process capture if foreground service startup fails.
            }
        }
        startCapture()
    }

    private fun startCapture() {
        syncParamsToCapture()
        uiState.isCapturing = chloeVibesApplication.startAudioCapture(uiState.audioSource)
        if (uiState.isCapturing) {
            // Successful re-arm clears a prior dead-man banner.
            uiState.watchdogTripped = false
            uiState.safetyMessage = null
            runPendingStart()
        } else {
            forgetPendingStart()
            val safety = chloeVibesApplication.currentSafetyUiState()
            uiState.watchdogTripped = safety.watchdogTripped
            uiState.safetyMessage = safety.message
        }
        applyKeepScreenOn(uiState.isCapturing)
    }

    private fun forgetPendingStart() {
        pendingAutoLockAfterStart = false
        pendingMetronomeAfterStart = false
    }

    /** What the button that started the listening was for. */
    private fun runPendingStart() {
        val findBoom = pendingAutoLockAfterStart
        val boop = pendingMetronomeAfterStart
        forgetPendingStart()
        if (findBoom) audioCaptureManager.onAutoLockButton()
        if (boop) {
            startMetronome()
            metronomeStartedCapture = metronome.isPlaying
        }
    }

    // -----------------------------------------------------------------------
    // SYNC metronome
    // -----------------------------------------------------------------------

    private fun startMetronome() {
        val lock = audioCaptureManager.autoLock
        if (lock.isLocked()) {
            // The tuned sound is the user's own now: it comes back when the metronome ends.
            uiState.syncFromParams(audioCaptureManager.currentParams)
            lock.keep()
        } else if (lock.isListening()) {
            lock.cancel()
        }
        val audio = getSystemService(Context.AUDIO_SERVICE) as AudioManager
        if (audio.requestAudioFocus(metronomeFocus) != AudioManager.AUDIOFOCUS_REQUEST_GRANTED || !metronome.start()) {
            audio.abandonAudioFocusRequest(metronomeFocus)
            uiState.safetyMessage = "The metronome could not play. Another app is using the sound."
            return
        }
        metronomeStartedCapture = false
        uiState.metronomeOn = true
        syncParamsToCapture()
    }

    private fun stopMetronome() {
        if (!metronome.isPlaying) return
        metronome.stop()
        (getSystemService(Context.AUDIO_SERVICE) as AudioManager).abandonAudioFocusRequest(metronomeFocus)
        uiState.metronomeOn = false
        syncParamsToCapture()
        if (metronomeStartedCapture) {
            metronomeStartedCapture = false
            stopCapture()
        }
    }

    private fun stopCapture() {
        metronomeStartedCapture = false
        stopMetronome()
        chloeVibesApplication.stopAudioCapture()
        uiState.isCapturing = false
        uiState.currentOutput = 0f
        uiState.gateOpen = false
        uiState.envelopeState = EnvelopeState.Idle
        uiState.bandEnergies = FloatArray(NUM_BANDS)
        uiState.climaxPhase = 0f
        applyKeepScreenOn(false)
    }

    /** Sticky safety rail: zero motors + stop audio capture if it owns output. */
    private fun emergencyStopAll() {
        chloeVibesApplication.emergencyStopAll()
        metronomeStartedCapture = false
        stopMetronome()
        uiState.isCapturing = false
        uiState.currentOutput = 0f
        uiState.gateOpen = false
        uiState.envelopeState = EnvelopeState.Idle
        uiState.bandEnergies = FloatArray(NUM_BANDS)
        uiState.climaxPhase = 0f
        val safety = chloeVibesApplication.currentSafetyUiState()
        uiState.watchdogTripped = safety.watchdogTripped
        uiState.safetyMessage = safety.message
        applyKeepScreenOn(false)
    }

    private fun applyKeepScreenOn(keepOn: Boolean) {
        if (keepOn) {
            window.addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        } else {
            window.clearFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON)
        }
    }

    /** Push all UI parameter values into the AudioCaptureManager. */
    private fun syncParamsToCapture() {
        audioCaptureManager.apply {
            manualTempoBpm = uiState.manualTempoBpm
            mainVolume = uiState.mainVolume
            strengthVolume = uiState.strengthVolume
            frequencyMode = uiState.frequencyMode
            targetFrequency = uiState.targetFrequency
            gateThreshold = uiState.gateThreshold
            autoGateAmount = uiState.autoGateAmount
            gateSmoothing = uiState.gateSmoothing
            thresholdKnee = uiState.thresholdKnee
            triggerMode = uiState.triggerMode
            binaryLevel = uiState.binaryLevel
            hybridBlend = uiState.hybridBlend
            dynamicCurve = uiState.dynamicCurve
            attackMs = uiState.attackMs
            decayMs = uiState.decayMs
            sustainLevel = uiState.sustainLevel
            releaseMs = uiState.releaseMs
            attackCurve = uiState.attackCurve
            decayCurve = uiState.decayCurve
            releaseCurve = uiState.releaseCurve
            minVibe = uiState.minVibe
            maxVibe = uiState.maxVibe
            outputGain = uiState.outputGain
            boomIntensity = uiState.boomIntensity
            outputSlewMs = uiState.outputSlewMs
            climaxEnabled = uiState.climaxEnabled
            climaxIntensity = uiState.climaxIntensity
            climaxBuildUpMs = uiState.climaxBuildUpMs
            climaxTeaseRatio = uiState.climaxTeaseRatio
            climaxTeaseDrop = uiState.climaxTeaseDrop
            climaxSurgeBoost = uiState.climaxSurgeBoost
            climaxPulseDepth = uiState.climaxPulseDepth
            climaxPattern = uiState.climaxPattern
            if (metronome.isPlaying) currentParams = SyncMetronome.params(currentParams)
        }
    }

    // -----------------------------------------------------------------------
    // BLE scanning
    // -----------------------------------------------------------------------

    private fun connectToDevice(address: String) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.BLUETOOTH_CONNECT)
            != PackageManager.PERMISSION_GRANTED
        ) {
            pendingConnectAddress = address
            bleConnectPermissionLauncher.launch(Manifest.permission.BLUETOOTH_CONNECT)
            return
        }
        chloeVibesApplication.armConnectedDeviceForCompanion()
        bleDeviceManager.connect(address)
        uiState.rememberedDeviceAddress = bleDeviceManager.rememberedDeviceAddress
        uiState.rememberedDeviceName = bleDeviceManager.rememberedDeviceName
    }

    private val bleConnectPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { granted ->
        val addr = pendingConnectAddress
        pendingConnectAddress = null
        if (granted && addr != null) {
            connectToDevice(addr)
        }
    }

    private fun scanForDevices() {
        val needed = mutableListOf<String>()

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            // Android 12+: Nearby Devices permissions only. The manifest
            // asserts neverForLocation on BLUETOOTH_SCAN, so no Location
            // permission (and no GPS) is needed to scan.
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.BLUETOOTH_SCAN)
                != PackageManager.PERMISSION_GRANTED
            ) {
                needed.add(Manifest.permission.BLUETOOTH_SCAN)
            }
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.BLUETOOTH_CONNECT)
                != PackageManager.PERMISSION_GRANTED
            ) {
                needed.add(Manifest.permission.BLUETOOTH_CONNECT)
            }
        } else {
            // Pre-Android 12: BLE scanning requires ACCESS_FINE_LOCATION
            if (ContextCompat.checkSelfPermission(this, Manifest.permission.ACCESS_FINE_LOCATION)
                != PackageManager.PERMISSION_GRANTED
            ) {
                needed.add(Manifest.permission.ACCESS_FINE_LOCATION)
            }
        }

        if (needed.isEmpty()) {
            discoveredDevices.clear()
            bleDeviceManager.startScan()
        } else {
            bleScanPermissionLauncher.launch(needed.toTypedArray())
        }
    }

    private val bleScanPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { permissions ->
        val allGranted = permissions.values.all { it }
        if (allGranted) {
            discoveredDevices.clear()
            bleDeviceManager.startScan()
        }
    }
}
