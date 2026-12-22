// ==========================================================================
// AudioCaptureManager.kt -- Android audio capture
//
// Uses Android's Visualizer API to capture system audio FFT, with
// AudioRecord (microphone) as fallback. The Visualizer API attaches to
// the system audio output session and provides frequency data directly.
//
// The processing loop runs on a dedicated thread at ~60Hz, feeding
// spectral data through the signal chain (analyzer -> gate -> envelope
// -> climax engine -> device output).
// ==========================================================================

package com.ashairfoil.chloevibes.audio

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioManager
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaRecorder
import android.media.audiofx.Visualizer
import android.media.projection.MediaProjection
import android.os.Build
import android.os.SystemClock
import android.util.Log
import androidx.annotation.RequiresApi
import androidx.core.content.ContextCompat
import java.util.concurrent.atomic.AtomicReference
import kotlin.math.exp
import kotlin.math.max
import kotlin.math.pow

// ---------------------------------------------------------------------------
// Audio source mode
// ---------------------------------------------------------------------------

enum class AudioSourceMode {
    /** System audio via Visualizer API (recommended). */
    SystemAudio,
    /** Microphone input via AudioRecord. */
    Microphone
}

// ---------------------------------------------------------------------------
// Processing state -- holds all live signal chain state
// ---------------------------------------------------------------------------

/**
 * Mutable state for the entire signal processing chain.
 * Updated on the processing thread, read by the UI thread.
 */
class ProcessingState {
    var analyzer = SpectralAnalyzer(48000f)
    var gate = Gate()
    val envelope = EnvelopeProcessor()
    var beatDetector = BeatDetector()
    val climaxEngine = ClimaxEngine()

    /** INPUT VOLUME is sensitivity only ([ForkedInput]): up, what it adds; down, the preset, unheard. */
    val secondVoice = SecondVoice()
    /** The gate of what crosses at the preset's own volume too; [lastGateOpen] shows either voice's. */
    var ownGateOpen: Boolean = false

    @Volatile var lastSpectralData = SpectralData()
    @Volatile var prevSpectralData: SpectralData? = null
    @Volatile var lastEnergy: Float = 0f
    @Volatile var lastGateOpen: Boolean = false
    @Volatile var lastEnvelopeOutput: Float = 0f
    @Volatile var lastFinalOutput: Float = 0f
    @Volatile var lastEnvelopeState: EnvelopeState = EnvelopeState.Idle
    /** Climax cycle progress in [0, 1) for UI CYCLE % readout. */
    @Volatile var lastClimaxPhase: Float = 0f
    /** What the gate heard and where hits started, for the live THRESHOLD display. */
    val trace = SignalTrace()
}

// ---------------------------------------------------------------------------
// ProcessingParams -- immutable snapshot of all signal processing parameters
// ---------------------------------------------------------------------------

/**
 * Immutable snapshot of all processing parameters. Swapped atomically via
 * AtomicReference so the processing loop reads a consistent set of values
 * each frame, preventing partial-read tearing during preset changes.
 */
data class ProcessingParams(
    // Bass-drum boom defaults (~125 BPM): kick lock, long natural decay, low floor.
    /** INPUT VOLUME: how hot the trigger's input runs. Sensitivity, never strength. */
    val mainVolume: Float = 1.90f,
    val frequencyMode: FrequencyMode = FrequencyMode.LowPass,
    val targetFrequency: Float = 120f,
    val gateThreshold: Float = 0.14f,
    val autoGateAmount: Float = 0f,
    val gateSmoothing: Float = 0.06f,
    val thresholdKnee: Float = 0.15f,
    val triggerMode: TriggerMode = TriggerMode.Hybrid,
    val binaryLevel: Float = 0.82f,
    val hybridBlend: Float = 0.58f,
    val dynamicCurve: Float = 1.2f,
    val attackMs: Float = 20f,
    val decayMs: Float = 375f,
    val sustainLevel: Float = 0.08f,
    val releaseMs: Float = 240f,
    val attackCurve: Float = 0.7f,
    val decayCurve: Float = 1.8f,
    val releaseCurve: Float = 1.3f,
    val minVibe: Float = 0f,
    val maxVibe: Float = 1f,
    val outputGain: Float = 1f,
    // Fall path is 1.0× this; rise is 0.35× (0.15× on large jumps). 42 ms boom trough.
    val outputSlewMs: Float = 42f,
    val climaxEnabled: Boolean = false,
    val climaxIntensity: Float = 0.7f,
    val climaxBuildUpMs: Float = 90_000f,
    val climaxTeaseRatio: Float = 0.18f,
    val climaxTeaseDrop: Float = 0.35f,
    val climaxSurgeBoost: Float = 0.5f,
    val climaxPulseDepth: Float = 0.18f,
    val climaxPattern: ClimaxPattern = ClimaxPattern.Wave,
    /** The volume the strength is measured at: the preset's own. The slider never moves it ([forkInput]). */
    val strengthVolume: Float = mainVolume,
    /** INTENSITY as last set: where FIND BOOM puts the gain ([withBoomIntensity]). */
    val boomIntensity: Float = DEFAULT_BOOM_INTENSITY
)

// ---------------------------------------------------------------------------
// AudioCaptureManager
// ---------------------------------------------------------------------------

/**
 * Manages audio capture from either system audio (Visualizer) or microphone
 * (AudioRecord), and runs the signal processing loop.
 */
class AudioCaptureManager(private val context: Context) {
    private val diagnosticsEnabled = context.applicationInfo.flags and
        android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE != 0
    @Volatile private var diagnosticCaptureFrames = 0L
    @Volatile private var diagnosticCaptureValues = 0L
    private var diagnosticDispatches = 0L
    private var diagnosticLastLogMs = 0L
    private val silentSystemAudioRecovery = SilentSystemAudioRecovery()
    private val frozenVisualizerDetector = FrozenVisualizerDetector()
    private val gateHeadroom = GateHeadroomTracker()
    @Volatile var captureStatus: String = "Stopped"
        private set
    private var visualizerSetupFailure: String? = null
    // Session control, intentionally separate from presets and persisted parameters.
    @Volatile var manualTempoBpm: Float = 0f

    // Processing state (thread-safe via volatile fields)
    val state = ProcessingState()
    val autoLock = AutoLockSupervisor()
    private val processingClock = AudioProcessingClock()

    /** Queue UI resets so the processing thread supplies the correct epoch. */
    fun requestClimaxReset() = processingClock.requestClimaxReset()

    // Audio source
    @Volatile var sourceMode: AudioSourceMode = AudioSourceMode.SystemAudio
        private set
    @Volatile private var visualizer: Visualizer? = null
    @Volatile private var audioRecord: AudioRecord? = null

    // Processing thread
    @Volatile private var processingThread: Thread? = null
    @Volatile private var microphoneThread: Thread? = null
    @Volatile private var running = false

    // Latest captured samples (written by capture, read by processing)
    private val sampleLock = Object()
    private var capturedSamples = FloatArray(0)
    private val captureCadence = AudioFrameCadence()
    @Volatile private var lastSampleTimeMs = 0L

    // Visualizer FFT magnitude data (linear, 0.0-1.0 per bin, Rust-parity)
    private var capturedMagnitudes = FloatArray(0)
    @Volatile private var useVisualizerFft = false
    @Volatile private var usePlaybackCapturePcm = false
    @Volatile private var visualizerSampleRate = 48000

    // Silent audio is valid input. Only missing callbacks trigger recovery.
    private companion object {
        const val STALL_TIMEOUT_MS = 3000L
        const val TARGET_FRAME_MS = 16L
    }

    // Signal processing parameters -- bundled into an immutable data class
    // and swapped atomically so the processing loop reads a consistent snapshot.
    private val paramsRef = AtomicReference(ProcessingParams())

    // Public accessors for UI thread to read/write individual parameters.
    // Each setter creates a new ProcessingParams snapshot via atomic swap.
    var mainVolume: Float
        get() = paramsRef.get().mainVolume
        set(v) { paramsRef.updateAndGet { it.copy(mainVolume = v) } }
    var strengthVolume: Float
        get() = paramsRef.get().strengthVolume
        set(v) { paramsRef.updateAndGet { it.copy(strengthVolume = v) } }
    var frequencyMode: FrequencyMode
        get() = paramsRef.get().frequencyMode
        set(v) { paramsRef.updateAndGet { it.copy(frequencyMode = v) } }
    var targetFrequency: Float
        get() = paramsRef.get().targetFrequency
        set(v) { paramsRef.updateAndGet { it.copy(targetFrequency = v) } }
    var gateThreshold: Float
        get() = paramsRef.get().gateThreshold
        set(v) { paramsRef.updateAndGet { it.copy(gateThreshold = v) } }
    var autoGateAmount: Float
        get() = paramsRef.get().autoGateAmount
        set(v) { paramsRef.updateAndGet { it.copy(autoGateAmount = v) } }
    var gateSmoothing: Float
        get() = paramsRef.get().gateSmoothing
        set(v) { paramsRef.updateAndGet { it.copy(gateSmoothing = v) } }
    var thresholdKnee: Float
        get() = paramsRef.get().thresholdKnee
        set(v) { paramsRef.updateAndGet { it.copy(thresholdKnee = v) } }
    var triggerMode: TriggerMode
        get() = paramsRef.get().triggerMode
        set(v) { paramsRef.updateAndGet { it.copy(triggerMode = v) } }
    var binaryLevel: Float
        get() = paramsRef.get().binaryLevel
        set(v) { paramsRef.updateAndGet { it.copy(binaryLevel = v) } }
    var hybridBlend: Float
        get() = paramsRef.get().hybridBlend
        set(v) { paramsRef.updateAndGet { it.copy(hybridBlend = v) } }
    var dynamicCurve: Float
        get() = paramsRef.get().dynamicCurve
        set(v) { paramsRef.updateAndGet { it.copy(dynamicCurve = v) } }
    var attackMs: Float
        get() = paramsRef.get().attackMs
        set(v) { paramsRef.updateAndGet { it.copy(attackMs = v) } }
    var decayMs: Float
        get() = paramsRef.get().decayMs
        set(v) { paramsRef.updateAndGet { it.copy(decayMs = v) } }
    var sustainLevel: Float
        get() = paramsRef.get().sustainLevel
        set(v) { paramsRef.updateAndGet { it.copy(sustainLevel = v) } }
    var releaseMs: Float
        get() = paramsRef.get().releaseMs
        set(v) { paramsRef.updateAndGet { it.copy(releaseMs = v) } }
    var attackCurve: Float
        get() = paramsRef.get().attackCurve
        set(v) { paramsRef.updateAndGet { it.copy(attackCurve = v) } }
    var decayCurve: Float
        get() = paramsRef.get().decayCurve
        set(v) { paramsRef.updateAndGet { it.copy(decayCurve = v) } }
    var releaseCurve: Float
        get() = paramsRef.get().releaseCurve
        set(v) { paramsRef.updateAndGet { it.copy(releaseCurve = v) } }
    var minVibe: Float
        get() = paramsRef.get().minVibe
        set(v) { paramsRef.updateAndGet { it.copy(minVibe = v) } }
    var maxVibe: Float
        get() = paramsRef.get().maxVibe
        set(v) { paramsRef.updateAndGet { it.copy(maxVibe = v) } }
    var boomIntensity: Float
        get() = paramsRef.get().boomIntensity
        set(v) { paramsRef.updateAndGet { it.copy(boomIntensity = v) } }
    var outputGain: Float
        get() = paramsRef.get().outputGain
        set(v) { paramsRef.updateAndGet { it.copy(outputGain = v) } }
    var outputSlewMs: Float
        get() = paramsRef.get().outputSlewMs
        set(v) { paramsRef.updateAndGet { it.copy(outputSlewMs = v) } }
    var climaxEnabled: Boolean
        get() = paramsRef.get().climaxEnabled
        set(v) { paramsRef.updateAndGet { it.copy(climaxEnabled = v) } }
    var climaxIntensity: Float
        get() = paramsRef.get().climaxIntensity
        set(v) { paramsRef.updateAndGet { it.copy(climaxIntensity = v) } }
    var climaxBuildUpMs: Float
        get() = paramsRef.get().climaxBuildUpMs
        set(v) { paramsRef.updateAndGet { it.copy(climaxBuildUpMs = v) } }
    var climaxTeaseRatio: Float
        get() = paramsRef.get().climaxTeaseRatio
        set(v) { paramsRef.updateAndGet { it.copy(climaxTeaseRatio = v) } }
    var climaxTeaseDrop: Float
        get() = paramsRef.get().climaxTeaseDrop
        set(v) { paramsRef.updateAndGet { it.copy(climaxTeaseDrop = v) } }
    var climaxSurgeBoost: Float
        get() = paramsRef.get().climaxSurgeBoost
        set(v) { paramsRef.updateAndGet { it.copy(climaxSurgeBoost = v) } }
    var climaxPulseDepth: Float
        get() = paramsRef.get().climaxPulseDepth
        set(v) { paramsRef.updateAndGet { it.copy(climaxPulseDepth = v) } }
    var climaxPattern: ClimaxPattern
        get() = paramsRef.get().climaxPattern
        set(v) { paramsRef.updateAndGet { it.copy(climaxPattern = v) } }

    // Output callback -- single motor (legacy) and dual motor
    var onOutputUpdate: ((Float) -> Unit)? = null
    /** Dual-motor callback: (motor1, motor2) for devices with independent motors. */
    var onDualOutputUpdate: ((Float, Float) -> Unit)? = null
    @Volatile var hasRecentInput: Boolean = false
        private set
    private var outputLevel: Float = 0f
    private var outputLevel2: Float = 0f

    /**
     * Monotonic [SystemClock.elapsedRealtime] stamp updated once per successful
     * processing frame. Application dead-man ages this; stale → stop motors.
     */
    @Volatile var lastPipelineHeartbeatMs: Long = 0L
        private set

    /**
     * Invoked on the processing thread when the loop exits after persistent
     * errors. Application must fence output and stop motors (fail-closed).
     */
    var onPipelineFailClosed: (() -> Unit)? = null

    /** Called when Visualizer produces silence and we auto-fallback to mic. */
    var onFallbackToMic: (() -> Unit)? = null

    /** Apply a preset to all signal processing parameters atomically. */
    fun applyPreset(preset: Preset) {
        autoLock.cancel()
        paramsRef.set(ProcessingParams(
            mainVolume = preset.mainVolume,
            frequencyMode = preset.frequencyMode,
            targetFrequency = preset.targetFrequency,
            gateThreshold = preset.gateThreshold,
            autoGateAmount = preset.autoGateAmount,
            gateSmoothing = preset.gateSmoothing,
            thresholdKnee = preset.thresholdKnee,
            triggerMode = preset.triggerMode,
            binaryLevel = preset.binaryLevel,
            hybridBlend = preset.hybridBlend,
            dynamicCurve = preset.dynamicCurve,
            attackMs = preset.attackMs,
            decayMs = preset.decayMs,
            sustainLevel = preset.sustainLevel,
            releaseMs = preset.releaseMs,
            attackCurve = preset.attackCurve,
            decayCurve = preset.decayCurve,
            releaseCurve = preset.releaseCurve,
            minVibe = preset.minVibe,
            maxVibe = preset.maxVibe,
            outputSlewMs = preset.outputSlewMs,
            climaxEnabled = preset.climaxEnabled,
            climaxIntensity = preset.climaxIntensity,
            climaxBuildUpMs = preset.climaxBuildUpMs,
            climaxTeaseRatio = preset.climaxTeaseRatio,
            climaxTeaseDrop = preset.climaxTeaseDrop,
            climaxSurgeBoost = preset.climaxSurgeBoost,
            climaxPulseDepth = preset.climaxPulseDepth,
            climaxPattern = preset.climaxPattern
        ))
    }

    fun startAutoLock() {
        val nowMs = processingClock.elapsedMs(System.nanoTime())
        autoLock.startListening(nowMs)
    }

    fun cancelAutoLock() {
        autoLock.cancel()
    }

    fun revertAutoLock() {
        paramsRef.updateAndGet { autoLock.revert(it) }
    }

    fun keepAutoLock() {
        autoLock.keep()
    }

    fun onAutoLockButton() {
        val nowMs = processingClock.elapsedMs(System.nanoTime())
        autoLock.onButton(nowMs)
    }

    var currentParams: ProcessingParams
        get() = paramsRef.get()
        set(v) { paramsRef.set(v) }

    /**
     * Start audio capture and processing.
     *
     * @param mode which audio source to use
     * @return true if started successfully
     */
    @Synchronized
    fun start(
        mode: AudioSourceMode = AudioSourceMode.SystemAudio,
        mediaProjection: MediaProjection? = null
    ): Boolean {
        if (running) return true
        // A stopped producer may still be unwinding a platform callback.
        // Never let it share engine state with a new processing thread.
        if (processingThread?.isAlive == true) return false
        sourceMode = mode
        visualizerSetupFailure = null
        silentSystemAudioRecovery.reset()
        frozenVisualizerDetector.reset()
        gateHeadroom.reset()
        usePlaybackCapturePcm = false
        captureStatus = if (mode == AudioSourceMode.SystemAudio) "Waiting for system audio"
            else "Waiting for microphone"
        synchronized(sampleLock) {
            capturedSamples = FloatArray(0)
            capturedMagnitudes = FloatArray(0)
            captureCadence.clear()
        }
        state.envelope.reset()
        state.secondVoice.reset()
        state.trace.reset()
        state.ownGateOpen = false
        state.beatDetector = BeatDetector()
        state.gate = Gate()
        state.analyzer = SpectralAnalyzer(48000f)
        state.lastSpectralData = SpectralData()
        outputLevel = 0f
        outputLevel2 = 0f
        hasRecentInput = false
        visualizerRestartFailures = 0
        running = true // The microphone worker must see this before it starts.

        Log.i("ChloeVibes", "Starting audio capture in mode: $mode (projection=${mediaProjection != null})")
        val started = when (mode) {
            AudioSourceMode.SystemAudio -> {
                if (mediaProjection != null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    startPlaybackCapture(mediaProjection)
                } else {
                    startVisualizer()
                }
            }
            AudioSourceMode.Microphone -> startMicrophone()
        }

        processingClock.onCaptureStartResult(started)
        if (started) {
            running = true
            // Arm heartbeat before the first frame so the Application watchdog
            // has a fresh baseline (avoids an immediate false trip).
            lastPipelineHeartbeatMs = SystemClock.elapsedRealtime()
            processingThread = Thread(::processingLoop, "ChloeVibes-Processing").apply {
                priority = Thread.MAX_PRIORITY
                isDaemon = true
                start()
            }
            Log.i("ChloeVibes", "Audio capture started successfully")
        } else {
            running = false
            captureStatus = if (mode == AudioSourceMode.SystemAudio)
                visualizerSetupFailure ?: "System audio unavailable"
                else "Microphone unavailable"
            Log.w("ChloeVibes", "Audio capture failed to start in mode: $mode")
        }
        return started
    }

    /** Stop audio capture and processing. */
    @Synchronized
    fun stop() {
        Log.i("ChloeVibes", "Stopping audio capture")
        captureStatus = "Stopped"
        running = false
        processingThread?.interrupt()
        val (oldVisualizer, oldRecord) = synchronized(sampleLock) {
            val old = Pair(visualizer, audioRecord)
            visualizer = null
            audioRecord = null
            captureCadence.clear()
            old
        }
        val oldMicThread = microphoneThread
        microphoneThread = null
        useVisualizerFft = false
        usePlaybackCapturePcm = false
        frozenVisualizerDetector.reset()
        // Fence callbacks before releasing resources. Platform AudioRecord.stop
        // may wait for an in-flight read, so cleanup must not block the UI.
        oldMicThread?.interrupt()
        Thread({
            runCatching { oldVisualizer?.enabled = false }
            runCatching { oldVisualizer?.release() }
            runCatching { oldRecord?.stop() }
            oldMicThread?.join(500L)
            runCatching { oldRecord?.release() }
        }, "ChloeVibes-CaptureCleanup").apply { isDaemon = true; start() }
        synchronized(sampleLock) { captureCadence.clear() }
        state.lastFinalOutput = 0f
        hasRecentInput = false
        lastPipelineHeartbeatMs = 0L
    }

    val isRunning: Boolean get() = running

    // -----------------------------------------------------------------------
    // Visualizer API (system audio)
    // -----------------------------------------------------------------------

    private fun startVisualizer(): Boolean {
        visualizerSetupFailure = null
        if (ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            visualizerSetupFailure = "System audio requires recording permission"
            captureStatus = visualizerSetupFailure!!
            return false
        }

        val result = initializeVisualizer(Visualizer.SUCCESS) {
            val viz = Visualizer(0) // session 0 = system audio output mix
            object : VisualizerSetupTarget {
                override fun configureCaptureSize(): Int {
                    val maxCapture = Visualizer.getCaptureSizeRange()[1]
                    return viz.setCaptureSize(maxCapture.coerceAtMost(FFT_SIZE))
                }

                override fun registerCaptureListener(): Int = viz.setDataCaptureListener(
                object : Visualizer.OnDataCaptureListener {
                    override fun onWaveFormDataCapture(
                        visualizer: Visualizer,
                        waveform: ByteArray,
                        samplingRate: Int
                    ) {
                        // Not used — we use FFT data instead for reliable amplitude
                    }

                    override fun onFftDataCapture(
                        visualizer: Visualizer,
                        fft: ByteArray,
                        samplingRate: Int
                    ) {
                        if (!running || visualizer !== this@AudioCaptureManager.visualizer || fft.size < 4) return
                        val numBins = fft.size / 2
                        val mags = FloatArray(numBins)
                        val isFrozen = frozenVisualizerDetector.observe(fft)
                        if (!isFrozen) {
                            // Linear magnitudes (no dB conversion). Matches Rust
                            // SpectralAnalyzer's linear FFT output so band energies
                            // have the same tonal balance on both platforms.
                            // Exclude DC bin 0 (fft[0]): static unsigned-PCM offset
                            // on unfed Visualizer buffers otherwise masquerades as
                            // 20-60 Hz sub-bass energy.
                            val linearScale = 2f / numBins.toFloat()
                            mags[0] = 0f
                            for (i in 1 until numBins) {
                                val re = fft[2 * i].toFloat()
                                val im = fft[2 * i + 1].toFloat()
                                val mag = kotlin.math.sqrt(re * re + im * im) * linearScale
                                mags[i] = mag.coerceIn(0f, 1f)
                            }
                        }
                        synchronized(sampleLock) {
                            if (!running || visualizer !== this@AudioCaptureManager.visualizer) return
                            capturedMagnitudes = mags
                            if (diagnosticsEnabled) {
                                diagnosticCaptureFrames++
                                diagnosticCaptureValues += fft.size
                            }
                            captureCadence.received(SystemClock.elapsedRealtime())
                            visualizerSampleRate = samplingRate / 1000
                            lastSampleTimeMs = SystemClock.elapsedRealtime()
                        }
                    }
                },
                Visualizer.getMaxCaptureRate(),
                false, // waveform — not needed
                true   // fft — use this instead
            )
                override fun enableCapture(): Int = synchronized(sampleLock) {
                    if (!running) throw IllegalStateException("Capture stopped before enable")
                    visualizer = viz
                    useVisualizerFft = true
                    try {
                        viz.setEnabled(true).also { status ->
                            if (status != Visualizer.SUCCESS) detachOwner()
                        }
                    } catch (e: Exception) {
                        // Do not let concurrent stop take ownership of a failed
                        // session; initializeVisualizer owns its cleanup.
                        detachOwner()
                        throw e
                    }
                }

                override fun detachOwner() {
                    synchronized(sampleLock) {
                        if (visualizer == null || visualizer === viz) {
                            visualizer = null
                            useVisualizerFft = false
                            capturedMagnitudes = FloatArray(0)
                            captureCadence.clear()
                            hasRecentInput = false
                        }
                    }
                }
                override fun disableCapture() { viz.setEnabled(false) }
                override fun release() { viz.release() }
            }
        }
        if (result.started) {
            captureStatus = "Waiting for system audio"
            lastSampleTimeMs = SystemClock.elapsedRealtime()
        } else {
            visualizerSetupFailure = result.failureMessage
            captureStatus = result.failureMessage ?: "System audio unavailable"
            Log.e("ChloeVibes", captureStatus, result.cause)
        }
        return result.started
    }

    // -----------------------------------------------------------------------
    // AudioRecord (microphone fallback)
    // -----------------------------------------------------------------------

    /**
     * True while telephony or VoIP audio is active. The silence/stall fallback
     * must never open the microphone mid-call and turn a private conversation
     * into toy output. AudioManager.mode needs no extra permission.
     */
    private fun isCallActive(): Boolean {
        val am = context.getSystemService(Context.AUDIO_SERVICE) as? AudioManager
        return am != null &&
            (am.mode == AudioManager.MODE_IN_CALL ||
                am.mode == AudioManager.MODE_IN_COMMUNICATION ||
                am.mode == AudioManager.MODE_RINGTONE)
    }

    @RequiresApi(Build.VERSION_CODES.Q)
    private fun startPlaybackCapture(projection: MediaProjection): Boolean {
        if (ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) {
            visualizerSetupFailure = "System audio requires recording permission"
            return false
        }

        var pendingRecord: AudioRecord? = null
        return try {
            val sampleRate = 48000
            val hopSize = FFT_SIZE / 2
            val bufferSize = AudioRecord.getMinBufferSize(
                sampleRate,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_FLOAT
            ).coerceAtLeast(FFT_SIZE * 4 * 2)

            val captureConfig = AudioPlaybackCaptureConfiguration.Builder(projection)
                .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                .addMatchingUsage(AudioAttributes.USAGE_GAME)
                .build()

            val audioFormat = AudioFormat.Builder()
                .setEncoding(AudioFormat.ENCODING_PCM_FLOAT)
                .setSampleRate(sampleRate)
                .setChannelMask(AudioFormat.CHANNEL_IN_MONO)
                .build()

            @Suppress("MissingPermission")
            val record = AudioRecord.Builder()
                .setAudioPlaybackCaptureConfig(captureConfig)
                .setAudioFormat(audioFormat)
                .setBufferSizeInBytes(bufferSize)
                .build()
            pendingRecord = record

            if (record.state != AudioRecord.STATE_INITIALIZED) {
                record.release()
                visualizerSetupFailure = "System audio playback capture could not initialize"
                return false
            }

            record.startRecording()
            if (record.recordingState != AudioRecord.RECORDSTATE_RECORDING) {
                record.release()
                visualizerSetupFailure = "System audio playback capture did not start"
                return false
            }

            audioRecord = record
            useVisualizerFft = false
            usePlaybackCapturePcm = true
            lastSampleTimeMs = SystemClock.elapsedRealtime()

            microphoneThread = Thread({
                val readBuffer = FloatArray(hopSize)
                val windowBuffer = FloatArray(FFT_SIZE)
                val zeroWindow = FloatArray(FFT_SIZE)
                var accumulatedSincePublish = 0
                var lastDataMs = SystemClock.elapsedRealtime()
                var lastPublishMs = 0L
                var lastSilentPublishMs = 0L
                try {
                    while (running && audioRecord === record) {
                        val read = record.read(
                            readBuffer,
                            0,
                            readBuffer.size,
                            AudioRecord.READ_NON_BLOCKING
                        )
                        val now = SystemClock.elapsedRealtime()
                        if (read < 0) {
                            Log.w("ChloeVibes", "Playback capture read failed: $read")
                            break
                        }
                        if (read > 0) {
                            lastDataMs = now
                            appendSamplesToWindow(windowBuffer, readBuffer, read)
                            accumulatedSincePublish += read
                            if (accumulatedSincePublish >= hopSize) {
                                // Horizon OS media.has delivers 3840-frame (80 ms) bursts.
                                // Space consecutive hops across the burst so the 60 Hz DSP
                                // thread processes every 21 ms hop without overwriting or
                                // starving between 80 ms blocks.
                                val sincePublish = now - lastPublishMs
                                if (lastPublishMs > 0L && sincePublish in 0L..17L) {
                                    try {
                                        Thread.sleep(18L - sincePublish)
                                    } catch (_: InterruptedException) {
                                        break
                                    }
                                }
                                val publishNow = SystemClock.elapsedRealtime()
                                lastPublishMs = publishNow
                                accumulatedSincePublish = 0
                                val snapshot = windowBuffer.copyOf()
                                synchronized(sampleLock) {
                                    if (running && audioRecord === record) {
                                        capturedSamples = snapshot
                                        if (diagnosticsEnabled) {
                                            diagnosticCaptureFrames++
                                            diagnosticCaptureValues += read
                                        }
                                        captureCadence.received(publishNow)
                                        lastSampleTimeMs = publishNow
                                    }
                                }
                            } else {
                                lastSampleTimeMs = now
                            }
                        } else {
                            // No active playback packets right now (e.g. VLC/Poweramp paused).
                            // Wait 220 ms (>2.5x Horizon OS's 80 ms block interval) before
                            // zeroing so normal inter-burst gaps never cause fake silence
                            // dropouts during live music, while Pause still zeroes promptly.
                            if (now - lastDataMs >= 220L && now - lastSilentPublishMs >= 45L) {
                                windowBuffer.fill(0f)
                                accumulatedSincePublish = 0
                                lastSilentPublishMs = now
                                synchronized(sampleLock) {
                                    if (running && audioRecord === record) {
                                        capturedSamples = zeroWindow
                                        captureCadence.received(now)
                                        lastSampleTimeMs = now
                                    }
                                }
                            }
                            try {
                                Thread.sleep(8L)
                            } catch (_: InterruptedException) {
                                break
                            }
                        }
                    }
                } catch (e: Exception) {
                    if (running && audioRecord === record) {
                        Log.w("ChloeVibes", "Playback capture stopped", e)
                    }
                }
            }, "ChloeVibes-PlaybackCapture").apply {
                priority = Thread.MAX_PRIORITY
                isDaemon = true
                start()
            }

            true
        } catch (e: Exception) {
            if (audioRecord === pendingRecord) audioRecord = null
            runCatching { pendingRecord?.release() }
            visualizerSetupFailure = "System audio capture failed (${e.javaClass.simpleName})"
            Log.w("ChloeVibes", "Playback capture initialization failed", e)
            false
        }
    }

    private fun startMicrophone(): Boolean {
        if (isCallActive()) return false
        if (ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO)
            != PackageManager.PERMISSION_GRANTED
        ) return false

        var pendingRecord: AudioRecord? = null
        return try {
            val sampleRate = 48000
            val hopSize = FFT_SIZE / 2
            val bufferSize = AudioRecord.getMinBufferSize(
                sampleRate,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_FLOAT
            ).coerceAtLeast(FFT_SIZE * 4 * 2) // ensure room for 50%-overlap hops

            @Suppress("MissingPermission")
            val record = AudioRecord(
                MediaRecorder.AudioSource.MIC,
                sampleRate,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_FLOAT,
                bufferSize
            )
            pendingRecord = record

            if (record.state != AudioRecord.STATE_INITIALIZED) {
                record.release()
                return false
            }

            record.startRecording()
            audioRecord = record
            useVisualizerFft = false
            usePlaybackCapturePcm = false
            lastSampleTimeMs = SystemClock.elapsedRealtime()

            // Mic capture runs on a 1024-sample hop (~46.9 Hz) into a 2048-sample window
            microphoneThread = Thread({
                val hopBuffer = FloatArray(hopSize)
                val windowBuffer = FloatArray(FFT_SIZE)
                try {
                    while (running && audioRecord === record) {
                        val read = record.read(hopBuffer, 0, hopBuffer.size, AudioRecord.READ_BLOCKING)
                        if (read < 0) {
                            Log.w("ChloeVibes", "Microphone read failed: $read")
                            break
                        }
                        if (read > 0) {
                            appendSamplesToWindow(windowBuffer, hopBuffer, read)
                            val samples = windowBuffer.copyOf()
                            synchronized(sampleLock) {
                                if (running && audioRecord === record) {
                                    capturedSamples = samples
                                    if (diagnosticsEnabled) {
                                        diagnosticCaptureFrames++
                                        diagnosticCaptureValues += read
                                    }
                                    captureCadence.received(SystemClock.elapsedRealtime())
                                    lastSampleTimeMs = SystemClock.elapsedRealtime()
                                }
                            }
                        }
                    }
                } catch (e: Exception) {
                    if (running && audioRecord === record) Log.w("ChloeVibes", "Microphone read stopped", e)
                }
            }, "ChloeVibes-MicCapture").apply {
                isDaemon = true
                start()
            }

            true
        } catch (e: Exception) {
            if (audioRecord === pendingRecord) audioRecord = null
            runCatching { pendingRecord?.release() }
            Log.w("ChloeVibes", "Microphone capture initialization failed", e)
            false
        }
    }

    // A failed recovery stays on the selected source; it never activates a mic.
    private var visualizerRestartFailures = 0

    // -----------------------------------------------------------------------
    // Processing loop (~60Hz)
    // -----------------------------------------------------------------------

    private fun processingLoop() {
        var captureWasMissing = true
        val outputDispatch = AudioOutputDispatch()
        var consecutiveErrors = 0
        var lastFrameNs = System.nanoTime()

        while (running) {
          try {
            val frameStartNs = System.nanoTime()
            val deltaTimeS = ((frameStartNs - lastFrameNs).toFloat() / 1_000_000_000f)
                .coerceIn(0.001f, 0.1f)
            lastFrameNs = frameStartNs
            val currentTimeMs = processingClock.elapsedMs(frameStartNs)
            processingClock.applyPendingClimaxReset(state.climaxEngine, frameStartNs)

            // Read all parameters once per frame for a consistent snapshot
            val params = paramsRef.get()

            val nowCaptureMs = SystemClock.elapsedRealtime()
            if (sourceMode == AudioSourceMode.Microphone && isCallActive()) {
                running = false
                onPipelineFailClosed?.invoke()
                break
            }
            if (nowCaptureMs - lastSampleTimeMs > STALL_TIMEOUT_MS) {
                if (sourceMode == AudioSourceMode.SystemAudio &&
                    useVisualizerFft &&
                    visualizerRestartFailures < 3
                ) {
                    visualizerRestartFailures++
                    val oldVisualizer = visualizer
                    visualizer = null
                    runCatching { oldVisualizer?.enabled = false }
                    runCatching { oldVisualizer?.release() }
                    synchronized(sampleLock) { captureCadence.clear() }
                    startVisualizer()
                    lastSampleTimeMs = nowCaptureMs
                } else {
                    Log.w("ChloeVibes", "Selected audio source stopped delivering frames")
                    captureStatus = visualizerSetupFailure
                        ?: "Selected audio source stopped delivering frames"
                    running = false
                    onPipelineFailClosed?.invoke()
                    break
                }
            }

            val frameStatus: AudioFrameCadence.Frame
            val samples: FloatArray
            val mags: FloatArray
            val frameSampleRate: Int
            synchronized(sampleLock) {
                frameStatus = captureCadence.poll(SystemClock.elapsedRealtime())
                samples = capturedSamples
                mags = capturedMagnitudes
                frameSampleRate = visualizerSampleRate
            }
            val freshCapture = frameStatus == AudioFrameCadence.Frame.Fresh
            val missingCapture = frameStatus == AudioFrameCadence.Frame.Missing
            hasRecentInput = !missingCapture
            if (sourceMode == AudioSourceMode.SystemAudio && useVisualizerFft) {
                val hasSignal = mags.any { it >= 0.001f }
                captureStatus = when {
                    missingCapture -> "Waiting for system audio"
                    hasSignal -> "System audio signal"
                    silentSystemAudioRecovery.exhausted ->
                        "System audio is silent; MIC uses room audio"
                    else -> "System audio is silent"
                }
                if (silentSystemAudioRecovery.observe(
                    nowCaptureMs, freshCapture && mags.isNotEmpty(), hasSignal,
                )) {
                    // Restore the old source recovery without secretly activating
                    // a microphone. Only fresh sustained silence counts; bounded
                    // retries cannot churn forever during an intentional pause.
                    captureStatus = "Retrying system audio (${silentSystemAudioRecovery.attempts}/3)"
                    Log.i("ChloeVibes", captureStatus)
                    val oldVisualizer = visualizer
                    visualizer = null
                    runCatching { oldVisualizer?.enabled = false }
                    runCatching { oldVisualizer?.release() }
                    synchronized(sampleLock) {
                        captureCadence.clear()
                        capturedMagnitudes = FloatArray(0)
                    }
                    startVisualizer()
                    lastSampleTimeMs = nowCaptureMs
                    continue
                }
            }
            if (freshCapture) visualizerRestartFailures = 0
            if (missingCapture && !captureWasMissing) {
                state.gate = Gate()
                state.secondVoice.reset()
                state.beatDetector = BeatDetector()
                state.analyzer = SpectralAnalyzer(48000f)
            }
            captureWasMissing = missingCapture
            val spectralData = when {
                missingCapture -> SpectralData()
                !freshCapture -> state.lastSpectralData
                useVisualizerFft && mags.isNotEmpty() -> {
                    // Build SpectralData from Visualizer magnitudes.
                    // Bin resolution depends on capture size and sample rate.
                    val sr = frameSampleRate.toFloat()
                    val captureSize = mags.size * 2
                    val binRes = sr / captureSize

                    // Calculate band energies from magnitude bins (skip DC bin 0)
                    val bandEnergies = FloatArray(NUM_BANDS)
                    for (b in 0 until NUM_BANDS) {
                        val loHz = BAND_EDGES[b]
                        val hiHz = BAND_EDGES[b + 1]
                        val loBin = (loHz / binRes).toInt().coerceIn(1, (mags.size - 1).coerceAtLeast(1))
                        val hiBin = (hiHz / binRes).toInt().coerceIn(loBin + 1, mags.size)
                        var sum = 0f
                        for (i in loBin until hiBin) sum += mags[i] * mags[i]
                        val count = (hiBin - loBin).coerceAtLeast(1)
                        bandEnergies[b] = kotlin.math.sqrt(sum / count)
                    }

                    // RMS of magnitudes as overall power proxy
                    var rmsSum = 0f
                    for (m in mags) rmsSum += m * m
                    val rmsPower = kotlin.math.sqrt(rmsSum / mags.size)

                    // Spectral centroid — skip the DC bin, mirroring
                    // SpectralAnalyzer and the Rust engine (skip(1)): DC
                    // magnitude inflates totalMag and biases the centroid
                    // downward. This path missed the 2026-05-29 fix.
                    var wSum = 0f; var tMag = 0f
                    for (i in 1 until mags.size) {
                        val freq = i * binRes
                        wSum += freq * mags[i]; tMag += mags[i]
                    }
                    val centroid = if (tMag > 1e-6f) wSum / tMag else 0f

                    // Spectral flux (use previous data stored in analyzer)
                    val flux = state.analyzer.computeFluxFrom(mags)

                    SpectralData(
                        bandEnergies = bandEnergies,
                        rmsPower = rmsPower,
                        spectralCentroid = centroid,
                        spectralFlux = flux,
                        dominantFrequency = 0f
                    )
                }
                else -> state.analyzer.analyze(samples, 1)
            }
            val captureEnergy = SpectralAnalyzer.extractEnergy(
                spectralData, params.frequencyMode, params.targetFrequency
            )
            val gateEnergy = gateHeadroom.observe(
                captureEnergy = captureEnergy,
                deltaTimeS = deltaTimeS,
                freshFrame = freshCapture && !missingCapture,
                mode = params.frequencyMode,
                targetFreq = params.targetFrequency
            )
            // INPUT VOLUME forks here: the gate hears the slider, the strength the same
            // moment at the preset's own volume. It sits behind the headroom tracker,
            // which would otherwise level the slider away again.
            val input = forkInput(
                atPreset = gateEnergy,
                gate = heardGateEnergy(gateEnergy, params.mainVolume, params.strengthVolume),
                strengthVolume = params.strengthVolume
            )
            val energy = input.energy

            if (freshCapture) {
                state.prevSpectralData = state.lastSpectralData
                state.lastSpectralData = spectralData
            }
            if (sourceMode == AudioSourceMode.SystemAudio && usePlaybackCapturePcm) {
                captureStatus = when {
                    missingCapture -> "Waiting for system audio"
                    spectralData.rmsPower > 0.0005f -> "System audio signal"
                    else -> "System audio is silent"
                }
            } else if (sourceMode == AudioSourceMode.Microphone) {
                captureStatus = when {
                    missingCapture -> "Waiting for microphone"
                    spectralData.rmsPower > 0.001f -> "Microphone signal"
                    else -> "Microphone is silent"
                }
            }
            state.lastEnergy = energy

            // Step 3: Gate (adaptive-headroom energy, so loud masters never pin 99% of the
            // Threshold slider at 1.0). Opens on what crosses at the slider and at the preset's
            // own volume; what only a raised INPUT VOLUME lets in belongs to the second voice.
            val ownInput = minOf(input.gate, gateEnergy)
            val thresholdHardClosed = triggerLine(params.gateThreshold, params.mainVolume) >= 0.999f
            val gateOpen = when {
                thresholdHardClosed -> {
                    state.gate.process(
                        ownInput, params.gateThreshold, params.autoGateAmount, params.gateSmoothing, gateEnergy
                    )
                    false
                }
                missingCapture -> false
                freshCapture -> state.gate.process(
                    ownInput, params.gateThreshold, params.autoGateAmount, params.gateSmoothing, gateEnergy
                )
                else -> state.ownGateOpen
            }
            state.secondVoice.listen(params, freshCapture, missingCapture, input.gate, gateEnergy)
            if (thresholdHardClosed) {
                if (state.envelope.state != EnvelopeState.Idle) state.envelope.reset()
                state.secondVoice.rest()
            }
            val effectiveThreshold = state.gate.effectiveThreshold(
                params.gateThreshold, params.autoGateAmount
            )
            state.ownGateOpen = gateOpen

            // Step 4: Beat detection
            state.beatDetector.setManualTempo(manualTempoBpm.takeIf { it > 0f })
            val (detectedOnset, onsetStrength) = if (freshCapture) {
                val flux = SpectralAnalyzer.extractFlux(
                    spectralData, state.prevSpectralData, params.frequencyMode, params.targetFrequency
                )
                state.beatDetector.process(flux, currentTimeMs)
            } else {
                state.beatDetector.advanceTime(currentTimeMs)
                Pair(false, 0f)
            }

            // Predictive onset: takePrefire injects strength floor + one-shot
            // latch (mirrors Rust BeatDetector::take_prefire). Confidence
            // decays without onsets so stale locks cannot ghost-fire.
            // With INPUT VOLUME down the preset's own gate asks for it too.
            val onsetAlreadyPlayed = detectedOnset && state.beatDetector.isPrefiredOnset(currentTimeMs)
            var isOnset = detectedOnset && !onsetAlreadyPlayed
            var onsetStr = onsetStrength
            var syntheticPrefire = false
            if (!detectedOnset && (gateOpen || state.secondVoice.presetGateOpen) && !missingCapture) {
                val preStr = state.beatDetector.takePrefire(currentTimeMs)
                if (preStr != null) {
                    isOnset = true
                    syntheticPrefire = true
                    onsetStr = preStr
                }
            }

            // Rust-parity onset pre-gate: single threshold 1.05 (matches envelope
            // drive; kills 1.02–1.05 dead band). Prefire strength is already ≥1.15.
            // Each voice takes the beats it hears itself. The second one goes first: with INPUT
            // VOLUME down it is the preset, unheard, and says how a late kick starts.
            state.secondVoice.step(
                currentTimeMs, params, input.gate, gateEnergy, effectiveThreshold,
                isOnset && onsetStr > 1.05f && maxOf(input.heard, energy) > params.gateThreshold * 0.40f,
                onsetStr, spectralData.spectralCentroid, onsetAlreadyPlayed
            )
            val isLateKick = state.secondVoice.startsLate(currentTimeMs, gateOpen)
            if (isOnset && (onsetStr <= 1.05f || minOf(input.heard, energy) <= params.gateThreshold * 0.40f)) {
                isOnset = false
            }

            // Step 5: Envelope. A kick heard late starts as the preset started it.
            val envelopeOutput = state.envelope.drive(
                gateOpen = gateOpen,
                energy = if (isLateKick) state.secondVoice.ownEnergy else energy,
                isOnset = isOnset || isLateKick,
                onsetStrength = if (isLateKick) state.secondVoice.ownOnset else onsetStr,
                currentTimeMs = currentTimeMs,
                triggerMode = params.triggerMode,
                threshold = effectiveThreshold,
                thresholdKnee = params.thresholdKnee,
                dynamicCurve = params.dynamicCurve,
                binaryLevel = params.binaryLevel,
                hybridBlend = params.hybridBlend,
                attackMs = state.secondVoice.attackMs(currentTimeMs, params.attackMs),
                decayMs = params.decayMs,
                sustainLevel = params.sustainLevel,
                releaseMs = params.releaseMs,
                attackCurve = params.attackCurve,
                decayCurve = params.decayCurve,
                releaseCurve = params.releaseCurve,
                spectralCentroid = spectralData.spectralCentroid,
                onsetAlreadyPlayed = state.secondVoice.isPlayedAhead(onsetAlreadyPlayed)
            )
            val startsPulse = isOnset && envelopeOutput > 0f && state.envelope.triggeredAt(currentTimeMs)
            if (syntheticPrefire && state.secondVoice.startsPresetPulse(currentTimeMs, startsPulse)) {
                state.beatDetector.confirmPrefire(currentTimeMs)
            }
            val voiceOutput = state.secondVoice.join(currentTimeMs, state.envelope, envelopeOutput, gateOpen)
            state.lastGateOpen = gateOpen || state.secondVoice.gateOpen
            state.lastEnvelopeOutput = voiceOutput
            state.lastEnvelopeState =
                if (voiceOutput > envelopeOutput) state.secondVoice.state else state.envelope.state
            state.trace.add(
                if (missingCapture) 0f else input.gate,
                state.secondVoice.hits(currentTimeMs, state.envelope.triggeredAt(currentTimeMs))
            )

            // Step 6: Climax engine. It builds on the music and the beats at the preset's own volume,
            // wherever INPUT VOLUME stands.
            val climaxOutput = state.climaxEngine.process(
                input = voiceOutput,
                energy = energy,
                gateOpen = gateOpen || state.secondVoice.presetGateOpen,
                isOnset = isOnset && gateOpen || state.secondVoice.presetBeat,
                onsetStrength = onsetStr,
                currentTimeMs = currentTimeMs,
                enabled = params.climaxEnabled,
                intensity = params.climaxIntensity,
                buildUpMs = params.climaxBuildUpMs,
                teaseRatio = params.climaxTeaseRatio,
                teaseDrop = params.climaxTeaseDrop,
                surgeBoost = params.climaxSurgeBoost,
                pulseDepth = params.climaxPulseDepth,
                pattern = params.climaxPattern,
                pulse = maxOf(voiceOutput, state.secondVoice.presetLevel),
                isHeard = gateOpen,
                peakLateMs = state.secondVoice.peakLateMs(params.attackMs)
            )
            state.lastClimaxPhase = if (params.climaxEnabled) {
                state.climaxEngine.phaseProgress(currentTimeMs, params.climaxBuildUpMs)
            } else {
                0f
            }

            // Step 7: Output mapping (shared with Rust via map_output) + slew.
            // mapOutput zeroes the target when silent or effectively zero, so
            // the motor pumps back to rest; the slew then smooths toward it.
            val isSilent = energy < 0.005f &&
                    !gateOpen &&
                    state.envelope.state == EnvelopeState.Idle && !state.secondVoice.isPlaying
            val silenceClass = missingCapture || isSilent
                    || (state.envelope.silenceEvent && !state.secondVoice.isPlaying)
                    || state.climaxEngine.silenceEvent
            val targetOutput = mapOutput(
                climaxOutput, params.minVibe, params.maxVibe, params.outputGain, silenceClass
            )
            // Silence-class (micro-pause / boom rest / deep deny) hard-snaps
            // past slew so the motor actually stops; large upward jumps punch.
            outputLevel = if (silenceClass || targetOutput <= 0.001f) {
                0f
            } else {
                smoothOutput(outputLevel, targetOutput, deltaTimeS, params.outputSlewMs)
            }
            val finalOutput = outputLevel.coerceIn(0f, sanitizeUnit(params.maxVibe))
            state.lastFinalOutput = finalOutput

            // Compute both motors even when motor 1 is already at zero.
            val motor2Target = if (silenceClass) {
                0f
            } else if (params.climaxEnabled) {
                mapOutput(state.climaxEngine.motor2Output, params.minVibe,
                    params.maxVibe, params.outputGain, false)
            } else {
                val be = spectralData.bandEnergies
                val lowE = be[0] + be[1] + be[2] + be[3]
                val highE = be[4] + be[5] + be[6] + be[7]
                val total = lowE + highE
                val trebleWeight = if (total > 1e-9f) (3f * highE / total).coerceIn(0f, 1f) else 0f
                finalOutput * trebleWeight
            }
            outputLevel2 = if (silenceClass || motor2Target <= 0.001f) 0f else
                smoothOutput(outputLevel2, motor2Target, deltaTimeS, params.outputSlewMs)
            val motor2Final = outputLevel2.coerceIn(0f, sanitizeUnit(params.maxVibe))
            if (running && outputDispatch.shouldSend(finalOutput, motor2Final)) {
                if (diagnosticsEnabled) diagnosticDispatches++
                val dualCb = onDualOutputUpdate
                if (dualCb != null) dualCb.invoke(finalOutput, motor2Final)
                else onOutputUpdate?.invoke(finalOutput)
            }

            // AUTO-LOCK supervisor: observes frame, manages listen/commit/glide
            if (freshCapture) {
                autoLock.pushFrame(currentTimeMs, spectralData, gateEnergy)
            }
            val updatedParams = autoLock.update(
                currentTimeMs,
                params
            )
            if (updatedParams !== params) {
                paramsRef.set(updatedParams)
            }
            if (diagnosticsEnabled) {
                val diagnosticNow = SystemClock.elapsedRealtime()
                if (diagnosticNow - diagnosticLastLogMs >= 2_000L) {
                    diagnosticLastLogMs = diagnosticNow
                    val captureKind = when {
                        usePlaybackCapturePcm -> "PlaybackPCM"
                        useVisualizerFft -> "VisualizerFFT"
                        else -> "MicPCM"
                    }
                    Log.d("ChloeVibes-DSP", "Audio output: source=$sourceMode kind=$captureKind frame=$frameStatus " +
                        "captureFrames=$diagnosticCaptureFrames captureValues=$diagnosticCaptureValues " +
                        "ageMs=${diagnosticNow - lastSampleTimeMs} rms=${spectralData.rmsPower} " +
                        "gateE=${input.gate} thr=${params.gateThreshold} " +
                        "energy=${state.lastEnergy} gate=$gateOpen silence=$silenceClass " +
                        "generated=$finalOutput,$motor2Final dispatches=$diagnosticDispatches " +
                        "ceiling=${params.maxVibe} gain=${params.outputGain}")
                }
            }

            // Frame completed successfully -- stamp dead-man heartbeat and
            // reset the error counter. Stamp after output so a hang inside
            // the BLE write path still ages out.
            lastPipelineHeartbeatMs = SystemClock.elapsedRealtime()
            consecutiveErrors = 0

            // Maintain ~60Hz by sleeping only the remainder of this frame budget.
            val elapsedMs = (System.nanoTime() - frameStartNs) / 1_000_000L
            val sleepMs = TARGET_FRAME_MS - elapsedMs
            if (sleepMs > 0L) {
                try {
                    Thread.sleep(sleepMs)
                } catch (_: InterruptedException) {
                    break
                }
            } else {
                Thread.yield()
            }
          } catch (e: Exception) {
              Log.e("ChloeVibes", "Processing frame error", e)
              consecutiveErrors++
              if (consecutiveErrors > 100) {
                  // Fail-closed: do not leave the last intensity on a body.
                  Log.w(
                      "ChloeVibes",
                      "Persistent processing errors ($consecutiveErrors consecutive), fail-closed"
                  )
                  running = false
                  captureStatus = "Audio processing stopped"
                  outputLevel = 0f
                  outputLevel2 = 0f
                  outputDispatch.reset()
                  state.lastFinalOutput = 0f
                  try {
                      val dualCb = onDualOutputUpdate
                      if (dualCb != null) {
                          dualCb.invoke(0f, 0f)
                      } else {
                          onOutputUpdate?.invoke(0f)
                      }
                  } catch (zeroErr: Exception) {
                      Log.e("ChloeVibes", "Fail-closed zero emit failed", zeroErr)
                  }
                  try {
                      onPipelineFailClosed?.invoke()
                  } catch (cbErr: Exception) {
                      Log.e("ChloeVibes", "onPipelineFailClosed failed", cbErr)
                  }
                  break
              }
          }
        }
    }
}

private fun appendSamplesToWindow(window: FloatArray, incoming: FloatArray, count: Int) {
    val n = count.coerceIn(0, incoming.size)
    if (n <= 0) return
    if (n >= window.size) {
        System.arraycopy(incoming, n - window.size, window, 0, window.size)
    } else {
        val keep = window.size - n
        System.arraycopy(window, n, window, 0, keep)
        System.arraycopy(incoming, 0, window, keep, n)
    }
}

/**
 * Detects frozen Android Visualizer buffers (such as Horizon OS / Quest where
 * media.has leaves libvisualizer unfed, repeating identical non-zero bytes at
 * 20 Hz forever). Zeroing frozen frames prevents ghost/possessed vibrations.
 */
internal class FrozenVisualizerDetector(
    private val frozenFramesThreshold: Int = 12
) {
    private var previousFft: ByteArray? = null
    private var identicalFrames: Int = 0

    fun observe(fft: ByteArray): Boolean {
        var hasAcContent = false
        for (i in 2 until fft.size) {
            if (fft[i].toInt() != 0) {
                hasAcContent = true
                break
            }
        }
        if (!hasAcContent) {
            identicalFrames = 0
            previousFft = null
            return false
        }
        val prev = previousFft
        if (prev != null && prev.contentEquals(fft)) {
            if (identicalFrames < frozenFramesThreshold) identicalFrames++
            return identicalFrames >= frozenFramesThreshold
        }
        previousFft = fft.copyOf()
        identicalFrames = 0
        return false
    }

    fun reset() {
        previousFft = null
        identicalFrames = 0
    }
}

/**
 * Maps band-extracted captureEnergy into [0, 0.985] for Gate threshold
 * comparison using a rolling peak headroom ceiling.
 *
 * Without headroom tracking, clamp(6 * E)^0.65 clips every loud master frame
 * above E = 0.167 to 1.0, collapsing the bassline bed and kicks into 99%-100%
 * of the Threshold slider. Anchoring the minimum ceiling at 0.20 preserves
 * quiet-track noise rejection while expanding smoothly on loud masters so the
 * entire 0%-100% slider separates kicks from the continuous bed.
 */
internal class GateHeadroomTracker(
    private val baseCeiling: Float = 0.20f,
    private val headroomMargin: Float = 1.06f,
    private val decayTauS: Float = 3.5f
) {
    private var rollingPeak: Float = baseCeiling
    private var lastMode: FrequencyMode? = null
    private var lastTargetFreq: Float = Float.NaN

    fun observe(
        captureEnergy: Float,
        deltaTimeS: Float,
        freshFrame: Boolean,
        mode: FrequencyMode,
        targetFreq: Float
    ): Float {
        if (!captureEnergy.isFinite() || captureEnergy <= 0f) {
            decay(deltaTimeS)
            return 0f
        }
        val focusChanged = mode != lastMode ||
            (mode != FrequencyMode.Full && kotlin.math.abs(targetFreq - lastTargetFreq) > 1f)
        if (focusChanged) {
            rollingPeak = baseCeiling
            lastMode = mode
            lastTargetFreq = targetFreq
        }
        decay(deltaTimeS)
        if (freshFrame && captureEnergy > rollingPeak) {
            rollingPeak = captureEnergy
        }
        val ceiling = max(baseCeiling, rollingPeak * headroomMargin)
        val normalized = (captureEnergy / ceiling).coerceAtLeast(0f)
        return normalized.toDouble().pow(0.65).toFloat().coerceIn(0f, 0.985f)
    }

    private fun decay(deltaTimeS: Float) {
        val dt = if (deltaTimeS.isFinite()) deltaTimeS.coerceIn(0f, 0.25f) else 0.016f
        rollingPeak = max(baseCeiling, rollingPeak * exp(-dt / decayTauS))
    }

    fun reset() {
        rollingPeak = baseCeiling
        lastMode = null
        lastTargetFreq = Float.NaN
    }
}

private fun sanitizeUnit(value: Float): Float =
    if (value.isFinite()) value.coerceIn(0f, 1f) else 0f

private fun normalizeCaptureEnergy(value: Float): Float {
    val boosted = sanitizeUnit(value * 6f)
    return sanitizeUnit(boosted.toDouble().pow(0.65).toFloat())
}

// INPUT VOLUME: the trigger's sensitivity, never the strength. Mirror of Rust
// audio::fork_input; the same table of values is tested on both sides.

/** Strengths a setting may carry. Every preset sits inside (0.80 to 2.80). */
internal const val MIN_STRENGTH_VOLUME = 0.5f
internal const val MAX_STRENGTH_VOLUME = 3f
/** Bass Drum's own volume, the default preset. */
internal const val DEFAULT_STRENGTH_VOLUME = 1.90f

/**
 * One frame's input behind the INPUT VOLUME fork. The slider moves what the trigger
 * hears and nothing else: it is a sensitivity control, never an intensity one. At a
 * preset's own volume all three are the numbers this engine always used.
 *
 * The toy follows the stronger of two voices. The first plays what crosses the THRESHOLD
 * line at the preset's own volume, on the same frame and as hard as the preset plays it;
 * with the slider down it waits until the moment crosses there too, and a kick it hears late
 * still lands as hard ([LateKick]). The second ([SecondVoice]) plays what crosses only because
 * the slider is up. One voice cannot do both: a kick's first capture window often holds only
 * part of its attack, and a slider that lets that part cross would start the kick there, with
 * the strength of a quiet one.
 */
internal data class ForkedInput(
    /** What the gate compares with THRESHOLD: the capture with the slider on it. */
    val gate: Float,
    /** [gate] on the scale of [energy], for the onset checks that belong to the trigger. */
    val heard: Float,
    /** What becomes strength: the same moment at the preset's own volume. 0 when the slider leaves nothing to hear. */
    val energy: Float
)

/** How much hotter (over 1) or cooler than its preset the trigger's input runs. 0 is silence. */
internal fun inputSensitivity(volume: Float, strengthVolume: Float): Float {
    val own = if (strengthVolume.isFinite()) strengthVolume else DEFAULT_STRENGTH_VOLUME
    val slider = if (volume.isFinite()) volume.coerceAtLeast(0f) else 0f
    return slider / own.coerceIn(MIN_STRENGTH_VOLUME, MAX_STRENGTH_VOLUME)
}

/**
 * The THRESHOLD line for [volume]. An INPUT VOLUME of 0 hears nothing, so it closes the line, also
 * one that is all the way down and lets everything through. Mirror of Rust audio::trigger_line.
 */
internal fun triggerLine(threshold: Float, volume: Float): Float = if (volume > 0f) threshold else 1f

/** [atPreset] (GateHeadroomTracker's scale, a 0.65 power of the capture) as the gate hears it. */
internal fun heardGateEnergy(atPreset: Float, volume: Float, strengthVolume: Float): Float =
    if (volume == strengthVolume) atPreset
    else (atPreset * inputSensitivity(volume, strengthVolume).pow(0.65f)).coerceIn(0f, 0.985f)

/** Fork one frame. [atPreset] is its level at the preset's own volume, [gate] the same as the trigger hears it. */
internal fun forkInput(atPreset: Float, gate: Float, strengthVolume: Float): ForkedInput =
    ForkedInput(
        gate, sanitizeUnit(gate * strengthVolume), if (gate > 0f) sanitizeUnit(atPreset * strengthVolume) else 0f
    )

/**
 * With INPUT VOLUME down the gate hears a kick a capture window or two later than at the
 * preset's own volume, and at its loudest. It is still the same kick and lands as hard as the
 * preset plays it: the preset's own voice runs along unheard, and the late hit is that one's
 * pulse, started later. Stepped every frame while the slider is down. Mirror of Rust audio::LateKick.
 */
class LateKick {
    private var ownMs = Float.NaN
    private var kickMs = Float.NaN
    private var ownLevel = 0f
    private var ownPeak = 0f
    private var isLate = false
    private var limit = 0f
    private var share = 1f
    private var firedMs = Float.NaN
    private var lateMs = 0f

    /** The toy has started since the preset's last pulse did. */
    val hasPlayed: Boolean get() = firedMs >= ownMs

    fun reset() {
        ownMs = Float.NaN
        kickMs = Float.NaN
        firedMs = Float.NaN
        isLate = false
        lateMs = 0f
    }

    /** The preset's own voice this frame, unheard, at [level]; it [fired] a pulse. */
    fun follow(nowMs: Float, fired: Boolean, level: Float) {
        if (fired) {
            ownMs = nowMs
            kickMs = nowMs
            ownPeak = 0f
        }
        ownLevel = level
        ownPeak = maxOf(ownPeak, level)
    }

    /** The beat the preset played ahead of time comes now. */
    fun arrive(nowMs: Float) {
        if (!ownMs.isNaN()) kickMs = nowMs
    }

    /** The preset started this kick a moment ago. */
    fun isRunning(nowMs: Float): Boolean = nowMs - kickMs <= SAME_KICK_MS

    /**
     * What the toy gets of the slider's voice at [level]: a late hit follows the preset's pulse up
     * while the gate [isOpen], never passes its peak, and fades from where it is. A hit in a sound
     * the preset holds is as strong as its moment.
     */
    fun play(nowMs: Float, fired: Boolean, isOpen: Boolean, level: Float): Float {
        if (fired) {
            isLate = isRunning(nowMs)
            limit = 0f
            share = 1f
            firedMs = nowMs
            lateMs = if (isLate) nowMs - ownMs else 0f
        }
        if (!isLate) return level
        limit = maxOf(limit, ownPeak)
        if (!isOpen) return minOf(level * share, limit)
        val toy = maxOf(minOf(level, limit), ownLevel)
        share = if (level > 0f) toy / level else 1f
        return toy
    }

    /** What is left of ATTACK for the slider's pulse: a late one is at full together with the preset's, not a second time after it. */
    fun attackMs(nowMs: Float, attackMs: Float): Float =
        if (isLate && nowMs - firedMs < attackMs) (attackMs - lateMs).coerceAtLeast(nowMs - firedMs) else attackMs

    /** How much later than the preset's pulse the toy's is at full: its delay, less the ATTACK that caught it up. */
    fun peakLateMs(attackMs: Float): Float =
        if (!isLate) 0f else if (attackMs < INSTANT_ATTACK_MS) lateMs else (lateMs - attackMs).coerceAtLeast(0f)

    internal companion object {
        /** Two capture windows and a frame: system audio is captured 20 times a second. */
        const val SAME_KICK_MS = 120f

        /** The envelope starts a pulse at full when its ATTACK is shorter than this. */
        private const val INSTANT_ATTACK_MS = 50f
    }
}

/**
 * The second voice behind INPUT VOLUME: its own gate and envelope. Slider up, it plays what
 * crosses only there, as soft as a hit right at the line. Slider down, it is the preset, unheard,
 * with everything the preset does: its gate, the beats it plays ahead of time, what CLIMAX builds
 * on; [LateKick] holds the toy to it. At the preset's own volume it rests.
 * Processing thread only. Mirror of Rust audio::SecondVoice.
 */
class SecondVoice {
    private var gate = Gate()
    private val envelope = EnvelopeProcessor()
    private val lateKick = LateKick()
    private var isRaised = false
    private var isLowered = false
    private var isOver = false
    private var isBeat = false
    private var level = 0f
    private var isFirstOpen = false
    private var quietHitMs = Float.NaN

    /** With the slider down, what the preset's own pulse started with: its energy, and its onset or 0 when the gate alone started it. */
    var ownEnergy: Float = 0f
        private set
    var ownOnset: Float = 0f
        private set

    /** The gate lets a moment through that only the slider hears. */
    val gateOpen: Boolean get() = isOver && isRaised

    /** With the slider down, the preset's own gate, the beat in its own pulse and that pulse's level. */
    val presetGateOpen: Boolean get() = isOver && isLowered
    val presetBeat: Boolean get() = isBeat && isLowered
    val presetLevel: Float get() = if (isLowered) level else 0f

    /** How much later than the preset's own pulse the toy's is at full ([LateKick.peakLateMs]). */
    fun peakLateMs(attackMs: Float): Float = lateKick.peakLateMs(attackMs)

    /** The last [join] took this voice in: the toy is not at rest. */
    var isPlaying: Boolean = false
        private set

    val state: EnvelopeState get() = envelope.state

    fun reset() {
        gate = Gate()
        rest()
    }

    /** Threshold at 100%: nothing plays. The auto-gate keeps what it learned. */
    fun rest() {
        envelope.reset()
        lateKick.reset()
        isOver = false
        isBeat = false
        level = 0f
        isFirstOpen = false
        quietHitMs = Float.NaN
        isPlaying = false
    }

    /**
     * First in a frame: this voice's gate. [heard] is the gate's input at the slider and [atPreset]
     * the same moment at the preset's own volume, which the auto-gate learns from.
     */
    fun listen(params: ProcessingParams, fresh: Boolean, missing: Boolean, heard: Float, atPreset: Float) {
        val sensitivity = inputSensitivity(params.mainVolume, params.strengthVolume)
        isRaised = sensitivity > 1f
        isLowered = sensitivity < 1f
        if (missing) isOver = false
        else if (fresh) isOver = gate.process(
            maxOf(heard, atPreset), triggerLine(params.gateThreshold, params.mainVolume),
            params.autoGateAmount, params.gateSmoothing, atPreset
        )
    }

    /** This voice's frame, after [listen] and with its numbers, before the first voice's; [line] is that one's threshold. */
    fun step(
        nowMs: Float,
        params: ProcessingParams,
        heard: Float,
        atPreset: Float,
        line: Float,
        isOnset: Boolean,
        onsetStrength: Float,
        spectralCentroid: Float,
        onsetAlreadyPlayed: Boolean
    ) {
        val isOpen = isOver && (isRaised || isLowered)
        val energy = sanitizeUnit((if (isRaised) minOf(heard, line) else atPreset) * params.strengthVolume)
        isBeat = isOnset && isOpen
        level = envelope.drive(
            gateOpen = isOpen,
            energy = energy,
            isOnset = isBeat,
            onsetStrength = if (isRaised) PLAIN_ONSET else onsetStrength,
            currentTimeMs = nowMs,
            triggerMode = params.triggerMode,
            threshold = line,
            thresholdKnee = params.thresholdKnee,
            dynamicCurve = params.dynamicCurve,
            binaryLevel = params.binaryLevel,
            hybridBlend = params.hybridBlend,
            attackMs = params.attackMs,
            decayMs = params.decayMs,
            sustainLevel = params.sustainLevel,
            releaseMs = params.releaseMs,
            attackCurve = params.attackCurve,
            decayCurve = params.decayCurve,
            releaseCurve = params.releaseCurve,
            spectralCentroid = spectralCentroid,
            onsetAlreadyPlayed = onsetAlreadyPlayed
        )
        if (!isLowered) return lateKick.reset()
        if (onsetAlreadyPlayed) lateKick.arrive(nowMs)
        val isStart = envelope.triggeredAt(nowMs)
        if (isStart) {
            ownEnergy = energy
            ownOnset = if (isBeat) onsetStrength else 0f
        }
        lateKick.follow(nowMs, isStart, level)
    }

    /**
     * With the slider down, the toy's own gate [isOpen] only now, on a kick the preset has started. The
     * first voice then plays that pulse, late: it starts with [ownEnergy] and [ownOnset].
     */
    fun startsLate(nowMs: Float, isOpen: Boolean): Boolean = isOpen && !isFirstOpen && lateKick.isRunning(nowMs)

    /** The first voice's ATTACK this frame ([LateKick.attackMs]). */
    fun attackMs(nowMs: Float, attackMs: Float): Float = lateKick.attackMs(nowMs, attackMs)

    /** A beat the preset played ahead of time is played for the toy only when its own gate let it through then. */
    fun isPlayedAhead(onsetAlreadyPlayed: Boolean): Boolean = onsetAlreadyPlayed && (!isLowered || lateKick.hasPlayed)

    /** This frame's beat starts a pulse at the preset's own volume; [isFirst]: one of the first voice. */
    fun startsPresetPulse(nowMs: Float, isFirst: Boolean): Boolean =
        if (isLowered) isBeat && level > 0f && envelope.triggeredAt(nowMs) else isFirst

    /**
     * The level the toy follows, from the first voice at [firstLevel] with its gate [isOpen]. Slider up:
     * the stronger voice; the micro-rest inside a held sound rests both. Slider down: [LateKick].
     */
    fun join(nowMs: Float, first: EnvelopeProcessor, firstLevel: Float, isOpen: Boolean): Float {
        isFirstOpen = isOpen
        val isResting = first.state == EnvelopeState.Sustain && first.silenceEvent
        isPlaying = !isLowered && level > 0f && !isResting
        if (isLowered) return lateKick.play(nowMs, first.triggeredAt(nowMs), isOpen, firstLevel)
        if (isPlaying && level > firstLevel && envelope.triggeredAt(nowMs)) quietHitMs = nowMs
        return if (isPlaying) maxOf(firstLevel, level) else firstLevel
    }

    /**
     * After [join]: the toy starts a hit with this frame, by the first voice's count or this one's.
     * A kick and its own quiet first window are one hit.
     */
    fun hits(nowMs: Float, isFirstHit: Boolean): Boolean =
        nowMs == quietHitMs || isFirstHit && !(nowMs - quietHitMs <= LateKick.SAME_KICK_MS)

    private companion object {
        /** Just over the 1.05 an onset needs to count: a soft hit starts on the beat, without a strong one's extra punch. */
        const val PLAIN_ONSET = 1.051f
    }
}

/**
 * The last [FRAMES] processing frames (about 4 s) of what the gate hears, and where a hit started,
 * for the live THRESHOLD display. The processing thread writes and any thread copies: a frame being
 * written may straddle, which a picture never shows. It feeds nothing back into the engine.
 */
class SignalTrace {
    private val levels = FloatArray(FRAMES)
    private val hits = BooleanArray(FRAMES)

    /** Frames written since the last [reset]. */
    @Volatile var frames: Long = 0L
        private set

    fun reset() {
        frames = 0L
    }

    fun add(level: Float, isHit: Boolean) {
        val frame = frames
        val slot = (frame % FRAMES).toInt()
        levels[slot] = level
        hits[slot] = isHit
        frames = frame + 1L
    }

    /** Copies the trace, oldest frame first; what has not been written yet is at rest. Returns [frames]. */
    fun copyTo(level: FloatArray, hit: BooleanArray): Long {
        val end = frames
        for (i in 0 until FRAMES) {
            val frame = end - FRAMES + i
            val slot = if (frame >= 0L) (frame % FRAMES).toInt() else -1
            level[i] = if (slot >= 0) levels[slot] else 0f
            hit[i] = slot >= 0 && hits[slot]
        }
        return end
    }

    companion object {
        const val FRAMES = 240
    }
}

private fun smoothingAlpha(deltaTimeS: Float, timeMs: Float): Float {
    if (timeMs <= 1f) return 1f
    val tau = (timeMs / 1000f).coerceAtLeast(0.001f)
    return (1f - exp(-deltaTimeS / tau)).coerceIn(0f, 1f)
}

/**
 * Map a shaped signal in [0,1] to a device output level: apply the active
 * output range [minVibe, maxVibe] and output gain. Returns 0 when silent or
 * when the signal is effectively zero, so the motor pumps back to rest between
 * hits. Mirror of Rust audio::map_output -- covered by the parity golden.
 */
internal fun mapOutput(
    shaped: Float,
    minVibe: Float,
    maxVibe: Float,
    gain: Float,
    isSilent: Boolean
): Float {
    if (isSilent || shaped <= 0.001f || !shaped.isFinite() ||
        !minVibe.isFinite() || !maxVibe.isFinite() || !gain.isFinite()) return 0f
    val ceiling = maxVibe.coerceIn(0f, 1f)
    val floor = minVibe.coerceIn(0f, ceiling)
    return ((floor + shaped * (ceiling - floor)) * gain.coerceAtLeast(0f))
        .coerceIn(0f, ceiling)
}

/**
 * Asymmetric output slew: rises fast (slewMs * 0.35, or 0.15 on large jumps)
 * and falls slower (slewMs), matching the Rust desktop output stage so the
 * haptic "pump" feel is identical on both platforms.
 */
private fun smoothOutput(
    current: Float,
    target: Float,
    deltaTimeS: Float,
    slewMs: Float
): Float {
    val jumpUp = target - current
    val upMs = if (jumpUp > 0.25f) {
        (slewMs * 0.15f).coerceIn(1f, 12f)
    } else {
        (slewMs * 0.35f).coerceAtLeast(1f)
    }
    val downMs = slewMs.coerceAtLeast(1f)
    val timeMs = if (target >= current) upMs else downMs
    val alpha = smoothingAlpha(deltaTimeS, timeMs)
    var next = (current + (target - current) * alpha).coerceIn(0f, 1f)
    // Hard snap to rest when the target is silence. Exponential slew never
    // quite reaches 0; Domi 0-20 steps + dither residual left a permanent
    // level-1 hum after the first hit. Mirrors gui.rs output stage.
    if (target <= 0.001f && next < 0.03f) {
        next = 0f
    }
    return next
}
