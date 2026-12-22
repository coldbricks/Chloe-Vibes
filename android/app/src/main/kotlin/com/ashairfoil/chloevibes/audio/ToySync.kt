// ==========================================================================
// ToySync.kt -- Lines the toy up with the sound the listener hears
//
// ChloeVibes hears the music live, before Bluetooth headphones play it. So the
// toy can wait for the sound ([ToyDelay]); it cannot start ahead of it. The
// metronome plays one boop per beat through the phone's normal media output,
// the same way to the toy as real music, so the delay found with it fits music.
// ==========================================================================

package com.ashairfoil.chloevibes.audio

import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioTrack
import kotlin.math.PI
import kotlin.math.cos
import kotlin.math.exp
import kotlin.math.max
import kotlin.math.roundToInt
import kotlin.math.sin

/** Where the sound comes out. Bluetooth adds a delay of its own, so each keeps its own setting. */
enum class SoundRoute(val label: String) {
    Speaker("speaker or wired"),
    Bluetooth("Bluetooth audio");

    companion object {
        // AudioDeviceInfo types: A2DP, hearing aid, BLE headset, BLE speaker, BLE broadcast.
        // Call audio (SCO) is left out: music does not play there.
        private val BLUETOOTH = setOf(8, 23, 26, 27, 30)

        fun of(outputTypes: List<Int>): SoundRoute = if (outputTypes.any { it in BLUETOOTH }) Bluetooth else Speaker
    }
}

/**
 * Holds every motor level back by the chosen time, in order. A stop never waits here: it goes to
 * the toy directly and calls [clear], which also voids a level that is already on its way.
 * [offer] and [clear] run under [lock], like the writes to the toy.
 */
internal class ToyDelay(
    private val lock: Any,
    private val nowMs: () -> Long,
    private val postAt: (atMs: Long, run: () -> Unit) -> Unit,
    private val send: (Float, Float) -> Unit
) {
    private var epoch = 0
    private var waiting = 0
    private var lastDueMs = 0L

    fun offer(motor1: Float, motor2: Float, delayMs: Int) {
        val now = nowMs()
        val wanted = now + delayMs.coerceIn(0, MAX_MS)
        if (waiting == 0 && wanted <= now) {
            send(motor1, motor2)
            return
        }
        // A shorter delay never lets a new level overtake an older one, the closing zero included.
        val due = if (waiting == 0) wanted else max(wanted, lastDueMs)
        lastDueMs = due
        waiting++
        val mine = epoch
        postAt(due) {
            synchronized(lock) {
                if (mine == epoch) {
                    waiting--
                    send(motor1, motor2)
                }
            }
        }
    }

    fun clear() {
        epoch++
        waiting = 0
    }

    companion object {
        const val MAX_MS = 500
        const val STEP_MS = 10

        fun snap(ms: Float): Int =
            if (ms.isFinite()) ((ms / STEP_MS).roundToInt() * STEP_MS).coerceIn(0, MAX_MS) else 0
    }
}

/** 120 BPM: a soft boop every half second. Main thread only. */
internal class SyncMetronome {
    private var track: AudioTrack? = null
    val isPlaying: Boolean get() = track != null

    fun start(): Boolean {
        if (track != null) return true
        val beat = beat()
        val player = runCatching {
            AudioTrack.Builder()
                .setAudioAttributes(
                    AudioAttributes.Builder()
                        .setUsage(AudioAttributes.USAGE_MEDIA)
                        .setContentType(AudioAttributes.CONTENT_TYPE_MUSIC)
                        .build()
                )
                .setAudioFormat(
                    AudioFormat.Builder()
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .setSampleRate(RATE_HZ)
                        .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                        .build()
                )
                .setTransferMode(AudioTrack.MODE_STATIC)
                .setBufferSizeInBytes(beat.size * 2)
                .build()
        }.getOrNull() ?: return false
        val playing = runCatching {
            check(player.write(beat, 0, beat.size) == beat.size)
            // The device repeats the one beat itself, so the tempo is exact to the sample.
            check(player.setLoopPoints(0, beat.size, -1) == AudioTrack.SUCCESS)
            player.play()
        }.isSuccess
        if (!playing) {
            player.release()
            return false
        }
        track = player
        return true
    }

    fun stop() {
        val player = track ?: return
        track = null
        runCatching { player.pause() }
        player.release()
    }

    companion object {
        const val RATE_HZ = 48_000
        const val BEAT_MS = 500
        const val BOOP_MS = 160

        /** The boop [t] seconds in: 6 ms rise, 587 to 494 Hz glide, 42 ms decay, click-free tail. */
        fun boop(t: Double): Double {
            val length = BOOP_MS / 1000.0
            if (t < 0.0 || t >= length) return 0.0
            val rise = if (t < 0.006) 0.5 * (1.0 - cos(PI * t / 0.006)) else exp(-(t - 0.006) / 0.042)
            val left = length - t
            val tail = if (left >= 0.020) 1.0 else 0.5 * (1.0 - cos(PI * left / 0.020))
            val cycles = 493.88 * t + (587.33 - 493.88) * 0.030 * (1.0 - exp(-t / 0.030))
            return 0.32 * rise * tail * sin(2.0 * PI * cycles)
        }

        fun beat(): ShortArray = ShortArray(RATE_HZ * BEAT_MS / 1000) {
            (boop(it.toDouble() / RATE_HZ) * Short.MAX_VALUE).roundToInt().toShort()
        }

        /**
         * While it runs the toy gives one short pulse per boop, so the beat is easy to place.
         * Ceiling, gain and input volume stay the user's own.
         */
        fun params(own: ProcessingParams): ProcessingParams = own.copy(
            frequencyMode = FrequencyMode.BandPass,
            targetFrequency = 540f,
            gateThreshold = 0.06f,
            autoGateAmount = 0f,
            gateSmoothing = 0.02f,
            triggerMode = TriggerMode.Binary,
            binaryLevel = 0.85f,
            attackMs = 4f,
            decayMs = 120f,
            sustainLevel = 0f,
            releaseMs = 60f,
            attackCurve = 1f,
            decayCurve = 1f,
            releaseCurve = 1f,
            minVibe = 0f,
            outputSlewMs = 8f,
            climaxEnabled = false
        )
    }
}
