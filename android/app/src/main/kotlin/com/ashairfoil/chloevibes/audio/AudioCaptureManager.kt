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

    @Volatile var lastSpectralData = SpectralData()
    @Volatile var prevSpectralData: SpectralData? = null
    @Volatile var lastEnergy: Float = 0f
    @Volatile var lastGateOpen: Boolean = false
    @Volatile var lastEnvelopeOutput: Float = 0f
    @Volatile var lastFinalOutput: Float = 0f
    @Volatile var lastEnvelopeState: EnvelopeState = EnvelopeState.Idle
    /** Climax cycle progress in [0, 1) for UI CYCLE % readout. */
    @Volatile var lastClimaxPhase: Float = 0f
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
    val climaxPattern: ClimaxPattern = ClimaxPattern.Wave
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

    val currentParams: ProcessingParams get() = paramsRef.get()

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
            val energy = sanitizeUnit(gateEnergy * params.mainVolume)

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

            // Step 3: Gate (uses adaptive-headroom gateEnergy so loud masters
            // never pin 99% of the Threshold slider at 1.0, and volume does not defeat it)
            val thresholdHardClosed = params.gateThreshold >= 0.999f
            val gateOpen = when {
                thresholdHardClosed -> {
                    state.gate.process(
                        gateEnergy, params.gateThreshold, params.autoGateAmount, params.gateSmoothing
                    )
                    false
                }
                missingCapture -> false
                freshCapture -> state.gate.process(
                    gateEnergy, params.gateThreshold, params.autoGateAmount, params.gateSmoothing
                )
                else -> state.lastGateOpen
            }
            if (thresholdHardClosed && state.envelope.state != EnvelopeState.Idle) {
                state.envelope.reset()
            }
            val effectiveThreshold = state.gate.effectiveThreshold(
                params.gateThreshold, params.autoGateAmount
            )
            state.lastGateOpen = gateOpen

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
            val onsetAlreadyPlayed = detectedOnset && state.beatDetector.isPrefiredOnset(currentTimeMs)
            var isOnset = detectedOnset && !onsetAlreadyPlayed
            var onsetStr = onsetStrength
            var syntheticPrefire = false
            if (!detectedOnset && gateOpen && !missingCapture) {
                val preStr = state.beatDetector.takePrefire(currentTimeMs)
                if (preStr != null) {
                    isOnset = true
                    syntheticPrefire = true
                    onsetStr = preStr
                }
            }

            // Rust-parity onset pre-gate: single threshold 1.05 (matches envelope
            // drive; kills 1.02–1.05 dead band). Prefire strength is already ≥1.15.
            if (isOnset && (onsetStr <= 1.05f || energy <= params.gateThreshold * 0.40f)) {
                isOnset = false
            }

            // Step 5: Envelope
            val envelopeOutput = state.envelope.drive(
                gateOpen = gateOpen,
                energy = energy,
                isOnset = isOnset,
                onsetStrength = onsetStr,
                currentTimeMs = currentTimeMs,
                triggerMode = params.triggerMode,
                threshold = effectiveThreshold,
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
                spectralCentroid = spectralData.spectralCentroid,
                onsetAlreadyPlayed = onsetAlreadyPlayed
            )
            if (syntheticPrefire && isOnset && envelopeOutput > 0f && state.envelope.triggeredAt(currentTimeMs)) {
                state.beatDetector.confirmPrefire(currentTimeMs)
            }
            state.lastEnvelopeOutput = envelopeOutput
            state.lastEnvelopeState = state.envelope.state

            // Step 6: Climax engine
            val climaxOutput = state.climaxEngine.process(
                input = envelopeOutput,
                energy = energy,
                gateOpen = gateOpen,
                isOnset = isOnset,
                onsetStrength = onsetStr,
                currentTimeMs = currentTimeMs,
                enabled = params.climaxEnabled,
                intensity = params.climaxIntensity,
                buildUpMs = params.climaxBuildUpMs,
                teaseRatio = params.climaxTeaseRatio,
                teaseDrop = params.climaxTeaseDrop,
                surgeBoost = params.climaxSurgeBoost,
                pulseDepth = params.climaxPulseDepth,
                pattern = params.climaxPattern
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
                    state.envelope.state == EnvelopeState.Idle
            val silenceClass = missingCapture || isSilent
                    || state.envelope.silenceEvent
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
                autoLock.pushFrame(currentTimeMs, spectralData, gateEnergy, detectedOnset)
            }
            val updatedParams = autoLock.update(
                currentTimeMs,
                state.beatDetector.tempoConfidence,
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
                        "gateE=$gateEnergy thr=${params.gateThreshold} " +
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
