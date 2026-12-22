package com.ashairfoil.chloevibes.audio

import kotlin.math.abs
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

/** SYNC: the levels that wait for the sound, the route each delay belongs to, and the metronome. */
class ToySyncTest {
    private var nowMs = 1_000L
    private val posted = ArrayList<Pair<Long, () -> Unit>>()
    private val sent = ArrayList<Pair<Long, Float>>()
    private val delay = ToyDelay(Any(), { nowMs }, { at, run -> posted.add(at to run) }, { motor1, _ -> sent.add(nowMs to motor1) })

    /** The delay thread: whatever is due by [untilMs], in the order it was posted. */
    private fun runUntil(untilMs: Long) {
        while (true) {
            val next = posted.filter { it.first <= untilMs }.minByOrNull { it.first } ?: break
            posted.remove(next)
            nowMs = maxOf(nowMs, next.first)
            next.second()
        }
        nowMs = untilMs
    }

    @Test
    fun `with no delay a level goes straight through`() {
        delay.offer(0.5f, 0.2f, 0)
        assertEquals(listOf(1_000L to 0.5f), sent)
        assertTrue(posted.isEmpty())
    }

    @Test
    fun `every level arrives late by exactly the delay and the closing zero comes last`() {
        val levels = listOf(0.9f, 0.6f, 0.3f, 0f)
        levels.forEachIndexed { i, level ->
            runUntil(1_000L + i * 16)
            delay.offer(level, level, 200)
        }
        runUntil(1_199L)
        assertTrue(sent.isEmpty())
        runUntil(2_000L)
        assertEquals(levels.mapIndexed { i, level -> 1_200L + i * 16 to level }, sent)
    }

    @Test
    fun `a shorter delay never lets a new level overtake an older one`() {
        delay.offer(0.9f, 0.9f, 300)
        runUntil(1_016L)
        delay.offer(0f, 0f, 0)
        runUntil(1_299L)
        assertTrue(sent.isEmpty())
        runUntil(1_300L)
        assertEquals(listOf(0.9f, 0f), sent.map { it.second }, "the toy ends at rest")
        runUntil(1_400L)
        delay.offer(0.4f, 0.4f, 0)
        assertEquals(1_400L to 0.4f, sent.last(), "and is on time again")
    }

    @Test
    fun `a stop drops what waits, also a level that is already on its way`() {
        delay.offer(0.9f, 0.9f, 100)
        delay.clear()
        runUntil(1_500L)
        assertTrue(sent.isEmpty())
        delay.offer(0.5f, 0.5f, 0)
        assertEquals(listOf(1_500L to 0.5f), sent, "the next start is not held up by it")
    }

    @Test
    fun `the delay stays in range and moves in steps of ten`() {
        delay.offer(1f, 1f, 9_000)
        assertEquals(1_500L, posted.single().first)
        assertEquals(listOf(0, 0, 180, 500, 0), listOf(-30f, 4f, 184f, 700f, Float.NaN).map(ToyDelay::snap))
    }

    @Test
    fun `bluetooth sound keeps a delay of its own and call audio does not count`() {
        assertEquals(SoundRoute.Speaker, SoundRoute.of(listOf(2, 3, 4)))
        assertEquals(SoundRoute.Speaker, SoundRoute.of(listOf(2, 7)))
        for (type in listOf(8, 23, 26, 27, 30)) assertEquals(SoundRoute.Bluetooth, SoundRoute.of(listOf(2, type)))
    }

    @Test
    fun `one loop is one beat at 120 BPM with silence and clean ends`() {
        val beat = SyncMetronome.beat()
        assertEquals(24_000, beat.size)
        assertEquals(0, beat.first().toInt())
        assertTrue(beat.maxOf { abs(it.toInt()) } in 6_000..10_500)
        val end = SyncMetronome.RATE_HZ * SyncMetronome.BOOP_MS / 1000
        assertTrue(abs(beat[end - 1].toInt()) < 20, "no click at the end")
        assertTrue(beat.drop(end).all { it.toInt() == 0 })
    }

    @Test
    fun `the metronome opens the gate once per beat through the real filter`() {
        val params = SyncMetronome.params(ProcessingParams())
        val beat = SyncMetronome.beat()
        val analyzer = SpectralAnalyzer(SyncMetronome.RATE_HZ.toFloat())
        val headroom = GateHeadroomTracker()
        val gate = Gate()
        val opened = ArrayList<Int>()
        var wasOpen = false
        var end = 2048
        while (end < beat.size * 10) {
            val window = FloatArray(2048) { beat[(end - 2048 + it) % beat.size] / 32_768f }
            val energy = SpectralAnalyzer.extractEnergy(analyzer.analyze(window), params.frequencyMode, params.targetFrequency)
            // As the live pipeline feeds it.
            val level = headroom.observe(energy, 1024f / SyncMetronome.RATE_HZ, true, params.frequencyMode, params.targetFrequency)
            val open = gate.process(level, params.gateThreshold, params.autoGateAmount, params.gateSmoothing)
            if (open && !wasOpen) opened.add(end)
            wasOpen = open
            end += 1024
        }
        assertEquals(10, opened.size, "$opened")
        opened.zipWithNext().forEach { (a, b) -> assertTrue(abs(b - a - beat.size) <= 1024, "$opened") }
    }

    @Test
    fun `the metronome's pulse keeps the user's ceiling, gain and input volume`() {
        val own = ProcessingParams(mainVolume = 0.7f, strengthVolume = 1.2f, maxVibe = 0.35f, outputGain = 2f, minVibe = 0.2f, climaxEnabled = true)
        val pulse = SyncMetronome.params(own)
        assertEquals(listOf(0.7f, 1.2f, 0.35f, 2f), listOf(pulse.mainVolume, pulse.strengthVolume, pulse.maxVibe, pulse.outputGain))
        assertEquals(0f, pulse.minVibe, "rest between two pulses")
        assertEquals(false, pulse.climaxEnabled)
    }
}
