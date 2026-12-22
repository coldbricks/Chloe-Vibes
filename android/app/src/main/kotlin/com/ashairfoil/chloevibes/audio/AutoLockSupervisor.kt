// ==========================================================================
// AutoLockSupervisor.kt -- FIND BOOM (AUTO-LOCK): tunes the envelope to the bass
// Mirror of desktop auto_lock.rs.
//
// One press listens to what the user's own LPF / HPF lets through, finds the
// hits in it, and measures how they slam and how long they ring. The gate line
// goes where it opens on those hits and closes between them; A, D, S and R
// become the curve that fits the median hit. All of it comes from the SOUND.
// TEMPO (beat detection, BPM) has no say here and is never written.
// ==========================================================================

package com.ashairfoil.chloevibes.audio

import java.util.ArrayDeque
import kotlin.math.abs
import kotlin.math.max
import kotlin.math.min
import kotlin.math.pow
import kotlin.math.roundToInt

sealed class AutoLockState {
    object Idle : AutoLockState()
    data class Listening(val validAudioMs: Float, val elapsedBudgetMs: Float) : AutoLockState()
    data class Locked(val scorePercent: Int, val report: LockReport? = null) : AutoLockState()
    data class NoLock(val reason: String) : AutoLockState()
}

data class LockReport(
    val bandLabel: String,
    val gateThreshold: Float,
    val attackMs: Float,
    val decayMs: Float,
    val sustainLevel: Float,
    val releaseMs: Float
)

data class LockParams(
    val frequencyMode: FrequencyMode,
    val targetFrequency: Float,
    val triggerMode: TriggerMode,
    val binaryLevel: Float,
    val hybridBlend: Float,
    val thresholdKnee: Float,
    val dynamicCurve: Float,
    val attackMs: Float,
    val decayMs: Float,
    val sustainLevel: Float,
    val releaseMs: Float,
    val attackCurve: Float,
    val decayCurve: Float,
    val releaseCurve: Float,
    val outputSlewMs: Float,
    val gateThreshold: Float,
    val gateSmoothing: Float,
    val autoGateAmount: Float,
    val climaxEnabled: Boolean
) {
    companion object {
        fun capture(p: ProcessingParams): LockParams = LockParams(
            frequencyMode = p.frequencyMode,
            targetFrequency = p.targetFrequency,
            triggerMode = p.triggerMode,
            binaryLevel = p.binaryLevel,
            hybridBlend = p.hybridBlend,
            thresholdKnee = p.thresholdKnee,
            dynamicCurve = p.dynamicCurve,
            attackMs = p.attackMs,
            decayMs = p.decayMs,
            sustainLevel = p.sustainLevel,
            releaseMs = p.releaseMs,
            attackCurve = p.attackCurve,
            decayCurve = p.decayCurve,
            releaseCurve = p.releaseCurve,
            outputSlewMs = p.outputSlewMs,
            gateThreshold = p.gateThreshold,
            gateSmoothing = p.gateSmoothing,
            autoGateAmount = p.autoGateAmount,
            climaxEnabled = p.climaxEnabled
        )

        fun lerp(a: LockParams, b: LockParams, t: Float): LockParams {
            fun l(x: Float, y: Float): Float = x + (y - x) * t
            return LockParams(
                frequencyMode = b.frequencyMode,
                triggerMode = b.triggerMode,
                targetFrequency = l(a.targetFrequency, b.targetFrequency),
                binaryLevel = l(a.binaryLevel, b.binaryLevel),
                hybridBlend = l(a.hybridBlend, b.hybridBlend),
                thresholdKnee = l(a.thresholdKnee, b.thresholdKnee),
                dynamicCurve = l(a.dynamicCurve, b.dynamicCurve),
                attackMs = l(a.attackMs, b.attackMs),
                decayMs = l(a.decayMs, b.decayMs),
                sustainLevel = l(a.sustainLevel, b.sustainLevel),
                releaseMs = l(a.releaseMs, b.releaseMs),
                attackCurve = l(a.attackCurve, b.attackCurve),
                decayCurve = l(a.decayCurve, b.decayCurve),
                releaseCurve = l(a.releaseCurve, b.releaseCurve),
                outputSlewMs = l(a.outputSlewMs, b.outputSlewMs),
                gateThreshold = l(a.gateThreshold, b.gateThreshold),
                gateSmoothing = l(a.gateSmoothing, b.gateSmoothing),
                autoGateAmount = b.autoGateAmount,
                climaxEnabled = b.climaxEnabled
            )
        }
    }

    fun applyTo(p: ProcessingParams): ProcessingParams = p.copy(
        frequencyMode = frequencyMode,
        targetFrequency = targetFrequency,
        triggerMode = triggerMode,
        binaryLevel = binaryLevel,
        hybridBlend = hybridBlend,
        thresholdKnee = thresholdKnee,
        dynamicCurve = dynamicCurve,
        attackMs = attackMs,
        decayMs = decayMs,
        sustainLevel = sustainLevel,
        releaseMs = releaseMs,
        attackCurve = attackCurve,
        decayCurve = decayCurve,
        releaseCurve = releaseCurve,
        outputSlewMs = outputSlewMs,
        gateThreshold = gateThreshold,
        gateSmoothing = gateSmoothing,
        autoGateAmount = autoGateAmount,
        climaxEnabled = climaxEnabled
    )

    fun hasDiverged(p: ProcessingParams, eps: Float = 1e-3f): Boolean {
        return frequencyMode != p.frequencyMode ||
            triggerMode != p.triggerMode ||
            abs(targetFrequency - p.targetFrequency) > eps ||
            abs(binaryLevel - p.binaryLevel) > eps ||
            abs(hybridBlend - p.hybridBlend) > eps ||
            abs(thresholdKnee - p.thresholdKnee) > eps ||
            abs(dynamicCurve - p.dynamicCurve) > eps ||
            abs(attackMs - p.attackMs) > eps ||
            abs(decayMs - p.decayMs) > eps ||
            abs(sustainLevel - p.sustainLevel) > eps ||
            abs(releaseMs - p.releaseMs) > eps ||
            abs(attackCurve - p.attackCurve) > eps ||
            abs(decayCurve - p.decayCurve) > eps ||
            abs(releaseCurve - p.releaseCurve) > eps ||
            abs(outputSlewMs - p.outputSlewMs) > eps ||
            abs(gateThreshold - p.gateThreshold) > eps ||
            abs(gateSmoothing - p.gateSmoothing) > eps ||
            abs(autoGateAmount - p.autoGateAmount) > eps ||
            climaxEnabled != p.climaxEnabled
    }
}

// ---------------------------------------------------------------------------
// INTENSITY -- how hard the hits land
// ---------------------------------------------------------------------------

const val DEFAULT_BOOM_INTENSITY = 0.8f

/** What INTENSITY 100% drives a plain hit to. Above full, so the toy's motor is up before the hit is over. */
private const val FULL_DRIVE = 1.35f

/** The loudness share of a plain hit: it is measured as the sound crosses the line, before its peak. */
private const val PLAIN_HIT_LOUDNESS = 0.6f

/** What a plain hit is worth before the gain. The line is left out: moving it moves no other control. */
internal fun plainHit(p: ProcessingParams): Float {
    val blend = p.hybridBlend.coerceIn(0f, 1f)
    val hit = when (p.triggerMode) {
        TriggerMode.Dynamic -> PLAIN_HIT_LOUDNESS
        TriggerMode.Binary -> p.binaryLevel
        TriggerMode.Hybrid -> PLAIN_HIT_LOUDNESS * (1f - blend) + p.binaryLevel * blend
    }
    return hit.coerceIn(0.3f, 1f)
}

/** INTENSITY: the gain, read as what it makes of a plain hit. 0..1. */
fun boomIntensityOf(p: ProcessingParams): Float = (p.outputGain * plainHit(p) / FULL_DRIVE).coerceIn(0f, 1f)

/** Moves INTENSITY to [value]; FIND BOOM uses it from then on. CEILING still has the last word. */
fun withBoomIntensity(p: ProcessingParams, value: Float): ProcessingParams {
    val v = if (value.isFinite()) value.coerceIn(0f, 1f) else DEFAULT_BOOM_INTENSITY
    return p.copy(outputGain = v * FULL_DRIVE / plainHit(p), boomIntensity = v)
}

internal data class FrameSample(
    val tMs: Float,
    val bandEnergies: FloatArray,
    val centroid: Float,
    /** The level the gate itself saw, behind the user's filter. */
    val preVolumeEnergy: Float,
    val valid: Boolean
)

internal data class Glide(
    val startedMs: Float,
    val from: LockParams,
    val to: LockParams
)

/** The bass hits of a few seconds of music: where the line belongs and the curve they have. */
internal data class Boom(
    val line: Float,
    /** How far the line could move and still open on the same hits. */
    val clearance: Float,
    val attackMs: Float,
    val decayMs: Float,
    val sustain: Float,
    val releaseMs: Float,
    val decayCurve: Float
)

/** Measures the hits in the gate's own level. Mirror of Rust auto_lock::find_boom. */
internal object BoomFinder {
    private const val FIRST_LINE = 10
    private const val LAST_LINE = 96
    private const val STEP_MS = 10f
    private const val MIN_HITS = 5
    /** The toy cannot render more pulses than this, nor rest in shorter gaps. */
    private const val MAX_HITS_PER_S = 5f
    private const val MIN_GAP_MS = 120f
    private const val MAX_OPEN_SHARE = 0.50f
    private const val MIN_CLEARANCE = 0.04f
    /** Quieter than this is a leak from above the filter, not bass. */
    private const val MIN_PEAK = 0.30f
    /** A bass note swells after it starts; only a rise this slow is a soft attack. */
    private const val SLAM_MS = 120f
    const val RELEASE_CURVE = 1.3f
    private val DECAY_CURVES = floatArrayOf(0.5f, 0.7f, 1f, 1.4f, 1.8f)
    private val DECAYS_MS = FloatArray(17) { 80f * 1.2f.pow(it) }
    /** A held note may stay at half, never at full: it throbs. */
    private val SUSTAINS = FloatArray(6) { 0.1f * it }
    private val RELEASES_MS = FloatArray(10) { 60f * 1.35f.pow(it) }

    /** When a gate at [line] opens on [level] and how long it stays open. Same hysteresis as [Gate]. */
    private class Openings(times: FloatArray, level: FloatArray, line: Float) {
        val at = ArrayList<Float>()
        val openMs = ArrayList<Float>()
        val gaps: FloatArray

        init {
            val close = line - (line * 0.25f).coerceIn(0.005f, 0.08f)
            var open = false
            for (i in level.indices) {
                val now = level[i] > if (open) close else line
                if (now && !open) at.add(times[i])
                if (!now && open) openMs.add(times[i] - at.last())
                open = now
            }
            gaps = FloatArray(max(0, at.size - 1)) { at[it + 1] - at[it] }.also { it.sort() }
        }
    }

    fun find(times: FloatArray, level: FloatArray): Boom? {
        if (times.size < 40) return null
        val (line, clearance) = findLine(times, level) ?: return null
        return fit(times, level, line, clearance)
    }

    /**
     * The line that opens once on every hit: the middle of the widest range in which moving it
     * changes nothing. Of two such ranges the one with the gate closed most of the time wins,
     * so a bass drum beats the drone under it.
     */
    private fun findLine(times: FloatArray, level: FloatArray): Pair<Float, Float>? {
        val seconds = (times.last() - times.first()) / 1000f
        val hits = IntArray(LAST_LINE + 1)
        val share = FloatArray(LAST_LINE + 1)
        val clean = BooleanArray(LAST_LINE + 1)
        for (i in FIRST_LINE..LAST_LINE) {
            val line = i / 100f
            val o = Openings(times, level, line)
            hits[i] = o.at.size
            share[i] = level.count { it > line } / level.size.toFloat()
            clean[i] = o.at.size >= MIN_HITS && o.at.size <= MAX_HITS_PER_S * seconds &&
                share[i] <= MAX_OPEN_SHARE && AutoLockSupervisor.percentileSorted(o.gaps, 0.2f) >= MIN_GAP_MS
        }
        var best = 0f
        var found: Pair<Float, Float>? = null
        for (i in FIRST_LINE..LAST_LINE) {
            if (!clean[i]) continue
            val same = max(1f, 0.1f * hits[i])
            var low = i
            var high = i
            while (low > FIRST_LINE && clean[low - 1] && abs(hits[low - 1] - hits[i]) <= same) low--
            while (high < LAST_LINE && clean[high + 1] && abs(hits[high + 1] - hits[i]) <= same) high++
            val clearance = (high - low + 1) / 100f
            val closed = 1f - share[(low + high) / 2]
            val score = clearance * closed * closed
            if (clearance >= MIN_CLEARANCE - 1e-4f && score > best + 1e-6f) {
                best = score
                found = Pair((low + high) / 200f, clearance)
            }
        }
        return found
    }

    /** The envelope whose curve lies closest to the median hit over [line]. */
    private fun fit(times: FloatArray, level: FloatArray, line: Float, clearance: Float): Boom? {
        val openings = Openings(times, level, line)
        val hit = medianHit(times, level, openings.at)
        if (hit.size < 6 || openings.openMs.isEmpty()) return null
        val gap = AutoLockSupervisor.percentileSorted(openings.gaps, 0.2f)
        val open = openings.openMs.toFloatArray().also { it.sort() }.let { AutoLockSupervisor.percentileSorted(it, 0.5f) }

        // The peak, then the ring down to the first quiet moment; after it the toy rests.
        var peak = 0
        for (i in 0 until min(hit.size, 30)) if (hit[i] > hit[peak]) peak = i
        var floor = hit[peak]
        for (i in peak until hit.size) floor = min(floor, hit[i])
        val span = max(1e-3f, hit[peak] - floor)
        if (hit[peak] < MIN_PEAK) return null
        var rise = 0
        while (hit[rise] < floor + 0.8f * span) rise++
        val n = max((gap / STEP_MS).toInt(), 12)
        val shape = FloatArray(n)
        for (i in 0 until min(n, hit.size)) {
            shape[i] = if (i < peak) 1f else (hit[i] - floor) / span
            if (i >= peak && shape[i] < 0.1f) { shape[i] = 0f; break }
        }

        val attackMs = if (rise * STEP_MS < SLAM_MS) 20f else rise * STEP_MS
        val releases = Array(RELEASES_MS.size) { r ->
            FloatArray(n) { (1f - it * STEP_MS / RELEASES_MS[r]).coerceAtLeast(0f).pow(RELEASE_CURVE) }
        }
        val fall = FloatArray(n)
        var best = Float.MAX_VALUE
        var boom: Boom? = null
        for ((d, decay) in DECAYS_MS.withIndex()) {
            if (d > 2 && decay > 0.85f * gap) break
            for (curve in DECAY_CURVES) {
                for (i in 0 until n) fall[i] = (1f - i * STEP_MS / decay).coerceAtLeast(0f).pow(curve)
                for (sustain in SUSTAINS) {
                    val held = if (sustain <= EnvelopeProcessor.PLUCK_SUSTAIN) min(open, decay) else open
                    val end = (held / STEP_MS).roundToInt().coerceIn(1, n)
                    var body = 0f
                    for (i in 0 until end) {
                        val off = sustain + (1f - sustain) * fall[i] - shape[i]
                        body += off * off
                    }
                    val from = sustain + (1f - sustain) * fall[end - 1]
                    for ((r, release) in releases.withIndex()) {
                        var error = body
                        for (i in end until n) {
                            val off = from * release[i - end] - shape[i]
                            error += off * off
                        }
                        // Of two curves that fit alike: the one that rests, is short and is plain.
                        val cost = error / n + 0.02f * sustain + 0.001f * abs(curve - 1f) +
                            (0.01f * decay + 0.002f * RELEASES_MS[r]) / gap
                        if (cost < best) {
                            best = cost
                            boom = Boom(line, clearance, attackMs, decay, sustain, RELEASES_MS[r], curve)
                        }
                    }
                }
            }
        }
        return boom
    }

    /** Level after each opening, median over the hits, until fewer than half of them still ring. */
    private fun medianHit(times: FloatArray, level: FloatArray, at: List<Float>): FloatArray {
        val out = ArrayList<Float>()
        val cursor = IntArray(at.size)
        val need = max(3, (at.size + 1) / 2)
        for (step in 0 until 150) {
            val now = ArrayList<Float>(at.size)
            for (k in at.indices) {
                val t = at[k] + step * STEP_MS
                if (t > times.last() || k + 1 < at.size && t >= at[k + 1] - 30f) continue
                while (cursor[k] + 1 < times.size && times[cursor[k] + 1] <= t) cursor[k]++
                now.add(level[cursor[k]])
            }
            if (now.size < need) break
            now.sort()
            out.add(AutoLockSupervisor.percentileSorted(now.toFloatArray(), 0.5f))
        }
        return out.toFloatArray()
    }
}

class AutoLockSupervisor {

    companion object {
        const val RING_WINDOW_MS: Float = 8000f
        /** Long enough to press it in the intro and have it lock when the bass comes in. */
        const val LISTEN_BUDGET_MS: Float = 30000f
        const val LISTEN_MIN_VALID_MS: Float = 4000f
        /** With hits this clear there is no need to wait for the full window. */
        const val EARLY_CLEARANCE: Float = 0.10f
        const val TRY_EVERY_MS: Float = 250f
        const val GLIDE_MS: Float = 1500f
        /** With no filter set, FIND BOOM brings Bass Drum's own. */
        const val BOOM_LPF_HZ: Float = 120f
        const val VALID_ENERGY: Float = 0.002f

        fun bandLabel(mode: FrequencyMode, hz: Float): String = when (mode) {
            FrequencyMode.Full -> "FULL"
            FrequencyMode.LowPass -> "LPF %.0f Hz".format(hz)
            FrequencyMode.HighPass -> "HPF %.0f Hz".format(hz)
            FrequencyMode.BandPass -> "BPF %.0f Hz".format(hz)
        }

        fun percentileSorted(sorted: FloatArray, p: Float): Float {
            if (sorted.isEmpty()) return 0f
            val idx = ((sorted.size - 1) * p).roundToInt()
            return sorted[idx.coerceIn(0, sorted.size - 1)]
        }
    }

    var state: AutoLockState = AutoLockState.Idle
        private set

    var snapshot: LockParams? = null
        private set
    /** Where INPUT VOLUME sat before the first lock; [revert] returns it there with [snapshot]. */
    var volumeBeforeLock: Float = DEFAULT_STRENGTH_VOLUME
        private set
    /** The same for the gain, which a lock moves to INTENSITY. */
    var gainBeforeLock: Float = 1f
        private set
    var lastReport: LockReport? = null
        private set

    private var listenFromMs: Float = 0f
    /** Start of the audio that may be judged; moves up when the user moves the filter. */
    private var heardFromMs: Float = 0f
    private var nextTryMs: Float = 0f
    private var heardFilter: Pair<FrequencyMode, Float>? = null
    private val frames = ArrayDeque<FrameSample>()
    private var glide: Glide? = null
    private var expected: LockParams? = null

    fun isListening(): Boolean = state is AutoLockState.Listening
    fun isLocked(): Boolean = state is AutoLockState.Locked
    fun canRevert(): Boolean = snapshot != null

    fun buttonLabel(nowMs: Float): String {
        return when (val s = state) {
            is AutoLockState.Idle -> "FIND BOOM"
            is AutoLockState.Listening -> {
                val sec = ((nowMs - listenFromMs) / 1000f).coerceAtLeast(0f)
                "TUNING %.0fs…".format(sec)
            }
            is AutoLockState.Locked -> "BOOM ${s.scorePercent}%"
            is AutoLockState.NoLock -> "NO LOCK — ${s.reason}"
        }
    }

    fun reportLine(): String? {
        val r = lastReport ?: return null
        return "%s · line %.0f%% · A %.0f · D %.0f · S %.0f%% · R %.0f".format(
            r.bandLabel, r.gateThreshold * 100f, r.attackMs, r.decayMs, r.sustainLevel * 100f, r.releaseMs
        )
    }

    fun onButton(nowMs: Float) {
        when (state) {
            is AutoLockState.Idle, is AutoLockState.NoLock -> startListening(nowMs)
            is AutoLockState.Listening -> cancel()
            is AutoLockState.Locked -> startListening(nowMs)
        }
    }

    fun startListening(nowMs: Float) {
        listenFromMs = nowMs
        heardFromMs = nowMs
        nextTryMs = 0f
        heardFilter = null
        state = AutoLockState.Listening(validAudioMs = 0f, elapsedBudgetMs = 0f)
    }

    fun cancel() {
        glide = null
        expected = null
        state = AutoLockState.Idle
    }

    fun revert(currentParams: ProcessingParams): ProcessingParams {
        glide = null
        expected = null
        state = AutoLockState.Idle
        val snap = snapshot ?: return currentParams
        snapshot = null
        return snap.applyTo(currentParams).copy(mainVolume = volumeBeforeLock, outputGain = gainBeforeLock)
    }

    fun keep() {
        glide = null
        expected = null
        snapshot = null
        state = AutoLockState.Idle
    }

    fun pushFrame(
        currentTimeMs: Float,
        spectral: SpectralData,
        preVolumeEnergy: Float
    ) {
        val valid = preVolumeEnergy >= VALID_ENERGY
        val sample = FrameSample(
            tMs = currentTimeMs,
            bandEnergies = spectral.bandEnergies.copyOf(),
            centroid = spectral.spectralCentroid,
            preVolumeEnergy = preVolumeEnergy,
            valid = valid
        )
        frames.addLast(sample)

        val cutoff = currentTimeMs - RING_WINDOW_MS
        while (frames.isNotEmpty() && frames.first.tMs < cutoff) {
            frames.removeFirst()
        }
    }

    fun update(
        nowMs: Float,
        currentParams: ProcessingParams
    ): ProcessingParams {
        var params = currentParams

        // Manual edit detection: if user edited knobs, dissolve lock
        expected?.let { exp ->
            if (exp.hasDiverged(params)) {
                glide = null
                expected = null
                snapshot = null
                state = AutoLockState.Idle
            }
        }

        // Advance glide
        glide?.let { g ->
            val p = ((nowMs - g.startedMs) / GLIDE_MS).coerceIn(0f, 1f)
            val eased = p * p * (3f - 2f * p)
            val current = LockParams.lerp(g.from, g.to, eased)
            params = current.applyTo(params)
            expected = LockParams.capture(params)
            if (p >= 1f) {
                glide = null
            }
        }

        val listening = state as? AutoLockState.Listening
        if (listening != null) {
            val filter = Pair(params.frequencyMode, params.targetFrequency)
            if (heardFilter != null && heardFilter != filter) heardFromMs = nowMs
            heardFilter = filter
            val validMs = calculateValidWindowMs(heardFromMs)
            val elapsedBudget = max(0f, nowMs - listenFromMs)
            state = AutoLockState.Listening(validMs, elapsedBudget)

            val budgetExhausted = elapsedBudget >= LISTEN_BUDGET_MS
            if (budgetExhausted && validMs < LISTEN_MIN_VALID_MS) {
                state = AutoLockState.NoLock("not enough audio")
            } else if (budgetExhausted || validMs >= LISTEN_MIN_VALID_MS && nowMs >= nextTryMs) {
                nextTryMs = nowMs + TRY_EVERY_MS
                params = tryCommit(nowMs, params, validMs, budgetExhausted)
            }
        }

        return params
    }

    private fun calculateValidWindowMs(fromMs: Float): Float {
        var total = 0f
        val frameList = frames.toList()
        for (i in 1 until frameList.size) {
            val prev = frameList[i - 1]
            val curr = frameList[i]
            if (curr.tMs < fromMs) continue
            val span = curr.tMs - max(prev.tMs, fromMs)
            if (prev.valid && curr.valid && span in 0f..100f) {
                total += span
            }
        }
        return total
    }

    private fun tryCommit(
        nowMs: Float,
        params: ProcessingParams,
        validMs: Float,
        lastChance: Boolean
    ): ProcessingParams {
        // The user's own filter decides what counts as boom. Only without one is it brought along.
        val filtered = params.frequencyMode != FrequencyMode.Full
        val mode = if (filtered) params.frequencyMode else FrequencyMode.LowPass
        val hz = if (filtered) params.targetFrequency else BOOM_LPF_HZ
        val heard = frames.filter { it.tMs >= heardFromMs }
        val times = FloatArray(heard.size) { heard[it].tMs }
        val level = if (filtered) FloatArray(heard.size) { heard[it].preVolumeEnergy } else gateLevel(heard, mode, hz)
        val boom = BoomFinder.find(times, level)
        if (boom == null || boom.clearance < EARLY_CLEARANCE && validMs < RING_WINDOW_MS - 500f && !lastChance) {
            if (lastChance) state = AutoLockState.NoLock("no clear bass hits")
            return params
        }

        val centroids = heard.filter { it.valid }.map { it.centroid }.sorted().toFloatArray()
        val target = mapBoom(boom, mode, hz, percentileSorted(centroids, 0.5f))
        if (snapshot == null) {
            snapshot = LockParams.capture(params)
            volumeBeforeLock = params.mainVolume
            gainBeforeLock = params.outputGain
        }

        val from = LockParams.capture(params)
        glide = Glide(startedMs = nowMs, from = from, to = target)

        // Enums switch immediately; auto-gate zeroed; climax disabled during boom; floats glide
        val committed = params.copy(
            // The gate is fitted at the preset's own volume, so INPUT VOLUME (the trigger's
            // sensitivity) returns there. 0 stays silent. The strength is never written.
            mainVolume = if (params.mainVolume > 0f) params.strengthVolume else 0f,
            frequencyMode = target.frequencyMode,
            triggerMode = target.triggerMode,
            autoGateAmount = target.autoGateAmount,
            climaxEnabled = false,
            outputGain = withBoomIntensity(target.applyTo(params), params.boomIntensity).outputGain
        )
        expected = LockParams.capture(committed)

        lastReport = LockReport(
            bandLabel = bandLabel(mode, hz),
            gateThreshold = target.gateThreshold,
            attackMs = target.attackMs,
            decayMs = target.decayMs,
            sustainLevel = target.sustainLevel,
            releaseMs = target.releaseMs
        )
        state = AutoLockState.Locked(
            scorePercent = (50f + 50f * (boom.clearance / 0.20f).coerceAtMost(1f)).roundToInt(),
            report = lastReport
        )
        return committed
    }

    /** What the gate would have seen behind another filter. The first pass only settles the headroom. */
    private fun gateLevel(heard: List<FrameSample>, mode: FrequencyMode, hz: Float): FloatArray {
        val headroom = GateHeadroomTracker()
        val level = FloatArray(heard.size)
        repeat(2) {
            for (i in heard.indices) {
                val dt = if (i == 0) 0f else (heard[i].tMs - heard[i - 1].tMs) / 1000f
                val energy = SpectralAnalyzer.extractEnergy(SpectralData(bandEnergies = heard[i].bandEnergies), mode, hz)
                level[i] = headroom.observe(energy, dt, true, mode, hz)
            }
        }
        return level
    }

    internal fun mapBoom(boom: Boom, mode: FrequencyMode, hz: Float, centroid: Float): LockParams {
        // The envelope bends S and R by the brightness of the sound; undo that, so the toy gets the fitted curve.
        val bright = ((centroid - 100f) / 4000f).coerceIn(0f, 1f)
        return LockParams(
            frequencyMode = mode,
            targetFrequency = hz,
            triggerMode = TriggerMode.Hybrid,
            binaryLevel = 0.88f,
            hybridBlend = 0.70f,
            thresholdKnee = 0.15f,
            dynamicCurve = 1.15f,
            attackMs = boom.attackMs,
            decayMs = boom.decayMs,
            sustainLevel = (boom.sustain / (1f - 0.25f * bright)).coerceIn(0f, 1f),
            releaseMs = boom.releaseMs / (1f + 0.4f * (1f - bright)),
            attackCurve = 0.7f,
            decayCurve = boom.decayCurve,
            releaseCurve = BoomFinder.RELEASE_CURVE,
            outputSlewMs = 30f,
            gateThreshold = boom.line,
            gateSmoothing = 0.04f,
            autoGateAmount = 0f,
            climaxEnabled = false
        )
    }
}
