// ==========================================================================
// AutoLockSupervisorTest.kt -- Unit tests for Android FIND BOOM / AutoLock
// ==========================================================================

package com.ashairfoil.chloevibes.audio

import org.junit.jupiter.api.Assertions.*
import org.junit.jupiter.api.Test
import kotlin.math.max
import kotlin.math.pow
import kotlin.math.sin

class AutoLockSupervisorTest {

    @Test
    fun `no lock on silence`() {
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)

        var params = ProcessingParams()
        var t = 1000f
        val dt = 25f

        // Longer than it listens
        while (t <= 33000f) {
            supervisor.pushFrame(
                currentTimeMs = t,
                spectral = SpectralData(),
                preVolumeEnergy = 0.0001f
            )
            params = supervisor.update(t, params)
            t += dt
        }

        assertEquals(AutoLockState.NoLock("not enough audio"), supervisor.state)
        assertEquals(ProcessingParams(), params)
    }

    /** The same table is tested in the Rust engine. */
    @Test
    fun `the curve is the ring of the sound and never the beat`() {
        for ((song, expected) in listOf(
            (400f to 120f) to listOf(0.445f, 20f, 80f, 0f, 60f, 0.5f),
            (480f to 160f) to listOf(0.445f, 20f, 115.2f, 0f, 60f, 0.5f),
            (900f to 160f) to listOf(0.445f, 20f, 115.2f, 0f, 60f, 0.5f),
            (500f to 240f) to listOf(0.445f, 20f, 165.888f, 0f, 109.35f, 0.5f),
            (700f to 400f) to listOf(0.495f, 20f, 286.654f, 0f, 199.29f, 0.5f)
        )) {
            val (every, ring) = song
            val b = find(8f) { bass(it, every, ring) }!!
            val got = listOf(b.line, b.attackMs, b.decayMs, b.sustain, b.releaseMs, b.decayCurve)
            got.zip(expected).forEach { (g, e) -> assertEquals(e, g, 0.01f + e * 0.001f, "$every/$ring: $got") }
        }
    }

    @Test
    fun `a weaker hit between the kicks stays under the line`() {
        val line = find(8f) { max(bass(it, 480f, 200f), 0.6f * bass(it + 240f, 480f, 200f)) }!!.line
        assertTrue(line > 0.48f && line < 0.80f, "line $line")
    }

    @Test
    fun `a held note throbs and a swell opens softly`() {
        val held = find(8f) { if (it % 1000f < 400f) 0.8f else 0.05f }!!
        val after350 = (1f - 350f / held.decayMs).coerceAtLeast(0f).pow(held.decayCurve)
        assertTrue(held.sustain + (1f - held.sustain) * after350 > 0.6f)
        assertTrue(held.sustain <= 0.5f, "half at most, however long the note")
        assertEquals(20f, held.attackMs)
        val swell = find(8f) {
            if (it % 1000f < 450f) 0.45f + 0.35f * ((it % 1000f) / 400f).coerceAtMost(1f) else 0.05f
        }!!
        assertTrue(swell.attackMs >= 120f, "attack ${swell.attackMs}")
    }

    @Test
    fun `a filter the user set stays, and without one the bass filter comes`() {
        for ((mode, hz) in listOf(
            FrequencyMode.LowPass to 90f, FrequencyMode.HighPass to 2000f, FrequencyMode.BandPass to 400f
        )) {
            val (supervisor, params) = lockFrom(ProcessingParams(frequencyMode = mode, targetFrequency = hz))
            assertTrue(supervisor.isLocked(), "$mode: ${supervisor.state}")
            assertEquals(mode to hz, params.frequencyMode to params.targetFrequency)
        }
        // Full: hats and voices would open the gate, so only the bass bands are listened to.
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)
        var params = ProcessingParams(frequencyMode = FrequencyMode.Full)
        var t = 1000f
        while (t <= 12000f) {
            val low = 0.3f * bass(t, 500f, 240f)
            val bands = FloatArray(8) { if (it < 2) low else 0.12f }
            supervisor.pushFrame(t, SpectralData(bandEnergies = bands), 0.9f)
            params = supervisor.update(t, params)
            t += 20f
        }
        assertTrue(supervisor.isLocked(), "state is ${supervisor.state}")
        assertEquals(FrequencyMode.LowPass to 120f, params.frequencyMode to params.targetFrequency)
    }

    @Test
    fun `without clear hits nothing is changed and it says so`() {
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)
        val before = ProcessingParams()
        assertEquals(before, feed(supervisor, before, 1000f, 32000f) { 0.6f + 0.02f * sin(it * 0.01f) })
        assertEquals(AutoLockState.NoLock("no clear bass hits"), supervisor.state)
        assertNull(supervisor.snapshot)
    }

    @Test
    fun `pressed in the intro it locks when the bass comes in`() {
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)
        // Hats leaking under the filter are no bass, however regular.
        val intro = feed(supervisor, ProcessingParams(), 1000f, 15000f) { 0.3f * bass(it, 480f, 60f) }
        assertTrue(supervisor.isListening())
        assertEquals(ProcessingParams(), intro)
        feed(supervisor, intro, 15020f, 27000f) { bass(it, 480f, 200f) }
        assertTrue(supervisor.isLocked(), "state is ${supervisor.state}")
    }

    @Test
    fun `moving the filter while it listens starts the listen over`() {
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)
        val kick = { t: Float -> bass(t, 500f, 240f) }
        var params = feed(supervisor, ProcessingParams(), 1000f, 4000f, kick).copy(targetFrequency = 80f)
        params = feed(supervisor, params, 4020f, 7900f, kick)
        assertTrue(supervisor.isListening(), "not yet four seconds behind the new filter")
        params = feed(supervisor, params, 7920f, 10000f, kick)
        assertTrue(supervisor.isLocked())
        assertEquals(80f, params.targetFrequency)
    }

    @Test
    fun `what is written undoes what the envelope adds`() {
        // It releases 1.4x longer on a dark sound and sustains 0.75x on a bright one.
        val boom = Boom(0.5f, 0.2f, 20f, 200f, 0.3f, 140f, 0.7f)
        val supervisor = AutoLockSupervisor()
        val dark = supervisor.mapBoom(boom, FrequencyMode.LowPass, 120f, 100f)
        val bright = supervisor.mapBoom(boom, FrequencyMode.LowPass, 120f, 4100f)
        assertEquals(140f, dark.releaseMs * 1.4f, 0.01f)
        assertEquals(140f, bright.releaseMs, 0.01f)
        assertEquals(0.3f, dark.sustainLevel, 1e-6f)
        assertEquals(0.3f, bright.sustainLevel * 0.75f, 1e-6f)
        assertEquals(200f to 0.7f, dark.decayMs to dark.decayCurve)
    }

    @Test
    fun `revert returns every setting and keep holds the tuned ones`() {
        val start = ProcessingParams(decayMs = 120f, sustainLevel = 0.5f, autoGateAmount = 0.4f, climaxEnabled = true)
        val (supervisor, params) = lockFrom(start)
        assertTrue(supervisor.isLocked())
        assertNotEquals(start.decayMs, params.decayMs)
        assertFalse(params.climaxEnabled)
        assertEquals(start, supervisor.revert(params))
        assertEquals(AutoLockState.Idle, supervisor.state)

        val (kept, tuned) = lockFrom(start)
        kept.keep()
        assertEquals(AutoLockState.Idle, kept.state)
        assertNull(kept.snapshot)
        assertEquals(tuned, kept.update(9000f, tuned))
    }

    @Test
    fun `a lock fits the same wherever input volume sat, and revert returns it`() {
        val own = lockFrom(ProcessingParams()).second
        assertEquals(own.strengthVolume, own.mainVolume)
        for (moved in listOf(0.6f, 8f)) {
            val (supervisor, params) = lockFrom(ProcessingParams().copy(mainVolume = moved))
            assertEquals(own, params, "a lock with the slider at $moved")
            // Trimming the sensitivity on top of a lock keeps the lock and the way back.
            val trimmed = supervisor.update(7540f, params.copy(mainVolume = 2.4f))
            assertTrue(supervisor.isLocked())
            assertEquals(2.4f, trimmed.mainVolume)
            assertEquals(moved, supervisor.revert(trimmed).mainVolume)
        }
        // 0 is silence, and a lock never wakes a silenced toy.
        val (supervisor, muted) = lockFrom(ProcessingParams().copy(mainVolume = 0f))
        assertTrue(supervisor.isLocked())
        assertEquals(0f, muted.mainVolume)
    }

    @Test
    fun `input volume moved during the glide stays where the user put it`() {
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)
        var params = ProcessingParams().copy(mainVolume = 5f)
        var t = 1000f
        while (!supervisor.isLocked() && t <= 9000f) { params = kick(supervisor, t, params); t += 20f }
        assertEquals(params.strengthVolume, params.mainVolume, "back to the preset's own at once")
        params = params.copy(mainVolume = 3.3f)
        repeat(100) { params = kick(supervisor, t, params); t += 20f }
        assertTrue(supervisor.isLocked())
        assertEquals(3.3f, params.mainVolume)
    }

    /** INTENSITY is where the hits land, whatever the gain was; revert brings the gain back. */
    @Test
    fun `a lock lands the hits at intensity and revert returns the gain`() {
        for (gain in listOf(0.2f, 1f, 6f)) {
            val (supervisor, params) = lockFrom(ProcessingParams().copy(outputGain = gain))
            assertTrue(supervisor.isLocked())
            assertEquals(DEFAULT_BOOM_INTENSITY, boomIntensityOf(params), 0.01f, "80 percent out of the box")
            assertTrue(plainHit(params) * params.outputGain >= 1f, "a plain hit reaches full")
            // Moving INTENSITY keeps the lock and the way back.
            val softer = supervisor.update(7540f, withBoomIntensity(params, 0.4f))
            assertTrue(supervisor.isLocked())
            assertEquals(0.4f, boomIntensityOf(softer), 1e-4f)
            assertEquals(gain, supervisor.revert(softer).outputGain)
        }
        val (_, own) = lockFrom(withBoomIntensity(ProcessingParams(), 0.35f))
        assertEquals(0.35f, boomIntensityOf(own), 0.01f, "the next lock keeps what was set")
    }

    @Test
    fun `intensity is the gain and nothing else`() {
        for (mode in TriggerMode.entries) for (value in listOf(0f, 0.25f, 0.8f, 1f)) {
            val p = ProcessingParams().copy(triggerMode = mode)
            val set = withBoomIntensity(p, value)
            assertEquals(value, boomIntensityOf(set), 1e-4f, "$mode")
            assertEquals(p.copy(outputGain = set.outputGain, boomIntensity = value), set)
            assertEquals(boomIntensityOf(set), boomIntensityOf(set.copy(gateThreshold = 0.9f)), "moving the line moves no other control")
        }
        assertEquals(DEFAULT_BOOM_INTENSITY, boomIntensityOf(withBoomIntensity(ProcessingParams(), Float.NaN)), 1e-4f, "nonsense falls back")
    }

    @Test
    fun `manual knob tweak dissolves lock safely`() {
        val (supervisor, tuned) = lockFrom(ProcessingParams())
        assertTrue(supervisor.isLocked())
        val params = supervisor.update(7540f, tuned.copy(attackMs = 85f))
        assertEquals(AutoLockState.Idle, supervisor.state, "Manual edit must dissolve lock")
        assertNull(supervisor.snapshot)
        assertEquals(85f, params.attackMs)
    }

    /** A bass hit every [everyMs]: there at once, gone after [ringMs], over a quiet floor. */
    private fun bass(tMs: Float, everyMs: Float, ringMs: Float): Float =
        0.05f + 0.75f * (1f - (tMs % everyMs) / ringMs).coerceAtLeast(0f)

    private fun find(seconds: Float, level: (Float) -> Float): Boom? {
        val times = FloatArray((seconds * 50f).toInt()) { it * 20f }
        return BoomFinder.find(times, FloatArray(times.size) { level(times[it]) })
    }

    /** 6.5 s of 120 BPM kicks from [start]; the supervisor and the params it left. */
    private fun lockFrom(start: ProcessingParams): Pair<AutoLockSupervisor, ProcessingParams> {
        val supervisor = AutoLockSupervisor()
        supervisor.startListening(1000f)
        return supervisor to feed(supervisor, start, 1000f, 7500f) { bass(it, 500f, 240f) }
    }

    private fun feed(
        supervisor: AutoLockSupervisor, start: ProcessingParams, fromMs: Float, toMs: Float, level: (Float) -> Float
    ): ProcessingParams {
        var params = start
        var t = fromMs
        while (t <= toMs) { params = kick(supervisor, t, params, level(t)); t += 20f }
        return params
    }

    private fun kick(
        supervisor: AutoLockSupervisor, t: Float, params: ProcessingParams, level: Float = bass(t, 500f, 240f)
    ): ProcessingParams {
        supervisor.pushFrame(t, SpectralData(bandEnergies = FloatArray(8) { level }), level)
        return supervisor.update(t, params)
    }
}
