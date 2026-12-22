package com.ashairfoil.chloevibes.audio

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class EnvelopeProcessorTest {
    @Test
    fun `first trigger starts immediately and reset rearms gate`() {
        val envelope = EnvelopeProcessor()
        assertTrue(drive(envelope, 0f) > 0f)
        assertTrue(envelope.triggeredAt(0f))
        envelope.reset()
        assertTrue(drive(envelope, 0f) > 0f)
        assertEquals(EnvelopeState.Decay, envelope.state)
    }

    @Test
    fun `sparse processing carries time through attack decay and release`() {
        val dense = EnvelopeProcessor()
        val sparse = EnvelopeProcessor()
        dense.trigger(1f, 100f, 1f, 80f)
        sparse.trigger(1f, 100f, 1f, 80f)
        for (now in 100..345 step 5) process(dense, now.toFloat())
        val denseOutput = process(dense, 350f)
        val sparseOutput = process(sparse, 350f)
        assertEquals(0.05f, denseOutput, 0.000001f)
        assertEquals(denseOutput, sparseOutput, 0.000001f)
        assertEquals(EnvelopeState.Release, sparse.state)
        assertEquals(0f, process(sparse, 400f), 0f)
        assertTrue(sparse.silenceEvent)
    }

    @Test
    fun `retrigger acknowledgment follows actual cooldown acceptance`() {
        val envelope = EnvelopeProcessor()
        envelope.trigger(1f, 100f, 1.2f, 20f)
        assertTrue(envelope.triggeredAt(100f))
        envelope.trigger(1f, 110f, 1.2f, 20f)
        assertFalse(envelope.triggeredAt(110f))
        envelope.trigger(1f, 130f, 1.2f, 20f)
        assertTrue(envelope.triggeredAt(130f))
    }

    @Test
    fun `invalid envelope frame stops and next valid trigger recovers`() {
        val envelope = EnvelopeProcessor()
        envelope.trigger(1f, 100f, 1f, 20f)
        assertEquals(0f, process(envelope, Float.NaN), 0f)
        assertTrue(envelope.silenceEvent)
        assertTrue(drive(envelope, 200f) > 0f)
    }

    @Test
    fun `gate threshold 0 percent stays constant open and 100 percent closes even at unity energy`() {
        val gate = Gate()
        // Zero threshold opens even on 0.0 energy and with autoGateAmount = 1.0
        assertTrue(gate.process(energy = 0f, manualThreshold = 0f, autoGateAmount = 1f, smoothing = 0.5f))
        assertEquals(0f, gate.effectiveThreshold(0f, 1f), 0f)

        // Open gate normally at mid threshold with unity energy
        assertTrue(gate.process(energy = 1f, manualThreshold = 0.5f, autoGateAmount = 0f, smoothing = 0.5f))

        // Raising threshold to 100% (1.0) immediately closes even when wasOpen=true and energy=1.0
        assertFalse(gate.process(energy = 1f, manualThreshold = 1f, autoGateAmount = 1f, smoothing = 0.9f))
        assertEquals(1f, gate.effectiveThreshold(1f, 1f), 0f)
    }

    // INPUT VOLUME: sensitivity, never strength. Mirrors src/audio.rs.

    @Test
    fun `input volume forks the way the desktop engine does`() {
        // The same tables as audio.rs: atPreset, gate -> heard, energy.
        for ((given, expected) in listOf(
            (0.40f to 0.55f) to (1.000f to 0.760f), // louder in the trigger, the same in the motor
            (0.40f to 0.30f) to (0.570f to 0.760f),
            (0.10f to 0.35f) to (0.665f to 0.190f),
            (0.70f to 0.70f) to (1.000f to 1.000f),
            (0.40f to 0.00f) to (0.000f to 0.000f) // volume 0 is silence
        )) {
            val input = forkInput(given.first, given.second, 1.9f)
            assertEquals(given.second, input.gate, 0f)
            assertEquals(expected.first, input.heard, 0.00001f)
            assertEquals(expected.second, input.energy, 0.00001f)
        }
        for ((volumes, ratio) in listOf(
            (1.9f to 1.9f) to 1f, (0f to 1.9f) to 0f, (3.8f to 1.9f) to 2f, (1.9f to 0.1f) to 3.8f,
            (6f to 9f) to 2f, (Float.NaN to 1.9f) to 0f, (1.9f to Float.NaN) to 1f
        )) assertEquals(ratio, inputSensitivity(volumes.first, volumes.second), 0.00001f)
        // A kick the lowered slider hears late. One frame: the preset's own pulse, the slider's, what the toy gets.
        val kick = LateKick()
        fun check(toy: Float, now: Float, own: Float, slider: Float, ownFires: Boolean = false, fires: Boolean = false, isOpen: Boolean = true) {
            kick.follow(now, ownFires, own)
            assertEquals(toy, kick.play(now, fires, isOpen, slider), 0.000001f, "at $now")
        }
        check(0.00f, 0f, 0.40f, 0.00f, ownFires = true, isOpen = false)
        check(0.40f, 50f, 0.35f, 0.70f, fires = true) // the same kick, a window later: no louder than the preset got
        check(0.50f, 66f, 0.50f, 0.65f) // it swells with the preset's pulse
        check(0.50f, 82f, 0.42f, 0.60f) // and does not fall before its own time
        check(0.45f, 98f, 0.38f, 0.45f)
        check(0.60f, 114f, 0.60f, 0.45f) // a slow attack goes as far up as the preset's
        check(0.40f, 130f, 0.55f, 0.30f, isOpen = false) // the gate closed: it fades from there
        check(0.00f, 500f, 0.10f, 0.00f, ownFires = true, isOpen = false) // a kick only the preset hears
        check(0.20f, 550f, 0.20f, 0.90f, fires = true) // heard a window later: its own limit
        check(0.70f, 621f, 0.05f, 0.70f, fires = true) // a louder moment in a sound the preset holds

        // The slow attack of a late kick ends together with the preset's.
        val slow = LateKick()
        slow.follow(0f, fired = true, level = 0f)
        slow.follow(50f, fired = false, level = 0.40f)
        slow.play(50f, fired = true, isOpen = true, level = 0f)
        assertEquals(30f, slow.attackMs(66f, 80f), 0f, "50 of its 80 ms are over")
        assertEquals(16f, slow.attackMs(66f, 20f), 0f, "nothing is left of a quick one: at full in its second frame")
        assertEquals(80f, slow.attackMs(130f, 80f), 0f, "the next kick has all of it")
        slow.follow(500f, fired = true, level = 0f)
        slow.play(500f, fired = true, isOpen = true, level = 0f)
        assertEquals(80f, slow.attackMs(516f, 80f), 0f, "heard at once")

        // The preset played a beat ahead of time. It is still the same kick a window after it came.
        val ahead = LateKick()
        ahead.follow(0f, fired = true, level = 0.25f)
        assertFalse(ahead.hasPlayed, "only the preset has")
        ahead.arrive(95f)
        ahead.follow(160f, fired = false, level = 0.20f)
        assertEquals(0.25f, ahead.play(160f, fired = true, isOpen = true, level = 0.55f), 0f)
        assertTrue(ahead.hasPlayed, "now the toy has too")
        for ((attack, late) in listOf(20f to 160f, 80f to 80f, 200f to 0f)) {
            assertEquals(late, ahead.peakLateMs(attack), 0f, "at full after the preset, with an attack of $attack")
        }
        ahead.follow(500f, fired = true, level = 0.25f)
        ahead.follow(660f, fired = false, level = 0.20f)
        assertEquals(0.55f, ahead.play(660f, fired = true, isOpen = true, level = 0.55f), 0f, "no beat came: another hit")
        assertEquals(0f, ahead.peakLateMs(20f), 0f, "on its own time")
    }

    @Test
    fun `every preset plays the numbers it always did until input volume is moved`() {
        assertEquals(DEFAULT_STRENGTH_VOLUME, ProcessingParams().strengthVolume, 0f)
        assertEquals(1.9f, ProcessingParams().copy(mainVolume = 4f).strengthVolume, 0f)
        assertEquals(1.2f, ProcessingParams(mainVolume = 1.2f).strengthVolume, 0f)
        for (preset in factoryPresets()) {
            assertTrue(preset.mainVolume in MIN_STRENGTH_VOLUME..MAX_STRENGTH_VOLUME, preset.name)
            for (level in listOf(0f, 0.02f, 0.13f, 0.40f, 0.985f)) {
                val gate = heardGateEnergy(level, preset.mainVolume, preset.mainVolume)
                assertEquals(level, gate, 0f)
                val old = (level * preset.mainVolume).coerceIn(0f, 1f)
                assertEquals(ForkedInput(level, old, old), forkInput(level, gate, preset.mainVolume))
            }
        }
        for (volume in listOf(0.8f, 1.35f, 1.9f, 2.8f)) for (mode in TriggerMode.entries) {
            // One gate and one envelope: the engine as it was before the fork.
            val gate = Gate()
            val envelope = EnvelopeProcessor()
            val before = List(FRAMES) { i ->
                val now = i * 1000f / 60f
                val level = risingKicks(now)
                val open = gate.process(level, LINE, 0f, 0f)
                drive(envelope, open, (level * volume).coerceIn(0f, 1f), now, mode)
            }
            assertEquals(before, play(mode, volume, volume, song = ::risingKicks), "$mode at $volume")
        }
    }

    @Test
    fun `input volume moves when the toy fires, never how hard`() {
        for (mode in TriggerMode.entries) {
            val own = play(mode, 1.9f, song = kicks(0.40f))
            assertEquals(25, hits(own), "$mode")
            assertTrue(own.max() in 0.10f..0.95f, "$mode: ${own.max()}")
            for (volume in listOf(1.3f, 3f, 10f)) {
                assertEquals(own, play(mode, volume, song = kicks(0.40f)), "$mode at $volume feels the same, frame for frame")
            }
            // Turned down far enough the hits are gone, not softer. 0 is silence.
            for (volume in listOf(0.6f, 0f)) {
                assertEquals(0f, play(mode, volume, song = kicks(0.40f)).max(), 0f, "$mode at $volume")
            }
        }
    }

    @Test
    fun `a quiet hit caught by input volume lands like one at the line`() {
        for (mode in TriggerMode.entries) {
            assertEquals(0f, play(mode, 1.9f, song = kicks(0.15f)).max(), 0f)
            val caught = play(mode, 4.5f, song = kicks(0.15f))
            assertTrue(hits(caught) == 25 && caught.max() > 0.03f, "$mode: ${hits(caught)}, ${caught.max()}")
            assertEquals(caught, play(mode, 10f, song = kicks(0.15f)), "$mode: more is not harder")
            val atTheLine = play(mode, 1.9f, song = kicks(LINE + 0.01f)).max()
            assertTrue(caught.max() <= atTheLine + 0.02f, "$mode: ${caught.max()} over $atTheLine")
        }
    }

    @Test
    fun `a kick that is still rising lands as hard as at the presets own volume`() {
        for (mode in TriggerMode.entries) {
            val own = play(mode, 1.9f, song = ::risingKicks)
            val atTheLine = play(mode, 1.9f, song = kicks(LINE + 0.01f)).max()
            for (volume in listOf(2.2f, 3f, 5f, 10f)) {
                val up = play(mode, volume, song = ::risingKicks)
                assertTrue(up.zip(own).all { (now, before) -> now >= before }, "$mode at $volume: nothing the preset plays gets softer")
                for ((now, before) in beats(up).zip(beats(own))) {
                    assertTrue(now <= maxOf(before, atTheLine) + 0.02f, "$mode at $volume: $before to $now")
                }
            }
            assertEquals(25, hits(play(mode, 5f, song = ::risingKicks)), "$mode")
        }
    }

    @Test
    fun `turned down, a kick that is still rising is dropped or lands as hard`() {
        for (mode in TriggerMode.entries) for (onset in listOf(0f, 1.3f)) {
            fun check(name: String, attackMs: Float, song: (Float) -> Float): List<Int> {
                val own = play(mode, 1.9f, attackMs = attackMs, onset = onset, song = song)
                return listOf(own).plus(listOf(1.5f, 1.2f, 0.95f).map { volume ->
                    val down = play(mode, volume, attackMs = attackMs, onset = onset, song = song)
                    for ((now, before) in beats(down).zip(beats(own))) {
                        assertTrue(now == 0f || now in before - 0.001f..before + 0.001f, "$name $mode, attack $attackMs, onset $onset at $volume: $before to $now")
                    }
                    down
                }).map(::hits)
            }
            for (attackMs in listOf(20f, 80f, 200f)) check("rising", attackMs, ::risingKicks)
            val left = check("short", 20f, ::shortKicks)
            assertTrue(left == left.sortedDescending() && left.last() in 1 until left.first(), "$mode: $left")
        }
    }

    @Test
    fun `with climax on, a late kick gets the boost the preset gives it`() {
        for (mode in TriggerMode.entries) for (attackMs in listOf(20f, 80f)) {
            fun at(volume: Float, climax: Boolean = true) =
                play(mode, volume, attackMs = attackMs, onset = 1.3f, climax = climax, song = ::risingKicks)
            val own = at(1.9f)
            if (attackMs < 50f) assertTrue(own.max() > at(1.9f, climax = false).max() + 0.08f, "$mode: there is a boost")
            for (volume in listOf(1.5f, 1.2f)) {
                val down = at(volume)
                assertTrue(hits(down) > 0, "$mode at $volume")
                for ((now, before) in beats(down).zip(beats(own))) {
                    assertTrue(now == 0f || now in before - SAME..before + SAME, "$mode, attack $attackMs at $volume: $before to $now")
                }
            }
        }
    }

    @Test
    fun `turned down, a beat the preset plays ahead of time is no harder`() {
        // Dense music: between the kicks it is over the line at the preset's own volume and under it at 0.9.
        // With a locked tempo the preset plays each kick early, as softly as the music is then.
        for (mode in TriggerMode.entries) for (attackMs in listOf(20f, 80f)) for (climax in listOf(false, true)) {
            val name = "$mode, attack $attackMs, climax $climax"
            fun at(volume: Float) = play(mode, volume, attackMs = attackMs, onset = 1.6f, climax = climax, ahead = AHEAD, sustain = 0.2f) { ms ->
                if (ms % 500f < 150f) 0.60f else 0.30f
            }
            val own = at(1.9f)
            val low = at(0.9f)
            for (beat in 1..23) {
                // From where the preset plays it until the kick is over.
                val frames = 30 * beat - AHEAD until 30 * beat + 9
                fun top(output: List<Float>) = frames.last { output[it] == output.subList(frames.first, frames.last + 1).max() }
                assertEquals(own[top(own)], low[top(low)], SAME, "$name, beat $beat")
                assertTrue(low[30 * beat - 1] < own[30 * beat - 1], "$name, beat $beat: the toy waits until it hears the kick")
                if (climax) continue // Its boost fades by the clock.
                for (i in 0..frames.last - top(low)) {
                    // An attack of 80 ms ends between two frames.
                    assertEquals(own[top(own) + i], low[top(low) + i], 0.02f, "$name, beat $beat, frame $i from its top")
                }
            }
        }
    }

    @Test
    fun `turned down, a sound that never leaves the line is hits again, each as hard as its moment`() {
        for (mode in TriggerMode.entries) {
            val wall = play(mode, 0.9f) { ms -> if (ms % 500f < 150f) 0.70f else 0.30f }
            val alone = play(mode, 1.9f, song = kicks(0.70f))
            // The very first kick opens both gates at once; from the second on only the slider hears one.
            for ((now, own) in beats(wall).zip(beats(alone))) assertEquals(own, now, 0.02f, "$mode")
            assertTrue(wall.chunked(30).drop(1).all { it.last() < 0.05f }, "$mode: rests between the kicks")
        }
    }

    @Test
    fun `the old volume was an amplifier, so these tests can see one`() {
        for (mode in listOf(TriggerMode.Dynamic, TriggerMode.Hybrid)) {
            val own = play(mode, 1.9f, song = kicks(0.40f)).max()
            val before = play(mode, 5f, strengthVolume = 5f, song = kicks(0.40f)).max()
            assertTrue(before > own + 0.05f, "$mode: $before against $own")
        }
    }

    @Test
    fun `input volume 0 is silence, also with the threshold all the way down`() {
        assertEquals(1f, triggerLine(0f, 0f), 0f)
        assertEquals(1f, triggerLine(0.4f, 0f), 0f)
        assertEquals(1f, triggerLine(0f, Float.NaN), 0f)
        assertEquals(0f, triggerLine(0f, 0.1f), 0f)
        assertEquals(0.4f, triggerLine(0.4f, 10f), 0f)
        assertFalse(Gate().process(energy = 0f, manualThreshold = triggerLine(0f, 0f), autoGateAmount = 0f, smoothing = 0f))
        val voice = SecondVoice()
        val off = ProcessingParams(gateThreshold = 0f).copy(mainVolume = 0f)
        voice.listen(off, fresh = true, missing = false, heard = 0f, atPreset = 0.9f)
        assertFalse(voice.presetGateOpen, "the preset, unheard, rests too")
    }

    @Test
    fun `the live trace is the last four seconds, oldest first`() {
        val trace = SignalTrace()
        val levels = FloatArray(SignalTrace.FRAMES)
        val hits = BooleanArray(SignalTrace.FRAMES)
        trace.add(0.25f, isHit = true)
        trace.copyTo(levels, hits)
        assertEquals(0.25f, levels.last(), 0f)
        assertTrue(hits.last() && hits.count { it } == 1 && levels.dropLast(1).all { it == 0f }, "one frame so far")
        for (i in 1..SignalTrace.FRAMES + 10) trace.add(i / 1000f, isHit = i % 30 == 0)
        trace.copyTo(levels, hits)
        for (i in levels.indices) {
            assertEquals((i + 11) / 1000f, levels[i], 0f, "frame $i")
            assertEquals((i + 11) % 30 == 0, hits[i], "frame $i")
        }
    }

    @Test
    fun `auto gate learns from the music, so input volume cannot drag the line along`() {
        // Loud and quiet hits taking turns, 20 s, Auto-Sense at 50 %.
        fun run(volume: Float): Triple<Float, Int, Int> {
            val gate = Gate()
            var wasOpen = false
            var loud = 0
            var quiet = 0
            for (i in 0 until 1200) {
                val now = i * 1000f / 60f
                val isLoud = now % 1000f < 500f
                val atPreset = if (now % 500f < 300f) (if (isLoud) 0.60f else 0.30f) else 0.02f
                val open = gate.process(heardGateEnergy(atPreset, volume, 1.9f), LINE, 0.5f, 0f, atPreset)
                if (now >= 10_000f && open && !wasOpen) { if (isLoud) loud++ else quiet++ }
                wasOpen = open
            }
            return Triple(gate.effectiveThreshold(LINE, 0.5f), loud, quiet)
        }
        val (line, loud, quiet) = run(1.9f)
        assertTrue(line in 0.38f..0.45f, "$line")
        assertEquals(10 to 0, loud to quiet)
        assertEquals(Triple(line, 10, 10), run(4.5f), "up: the same line, and the quiet hits cross it")
        assertEquals(Triple(line, 0, 0), run(0.7f), "down: the same line, and nothing does")
    }

    /** 120 BPM, 150 ms hits whose gate input is [hit] at the preset's own volume, over a near-silent bed. */
    private fun kicks(hit: Float): (Float) -> Float = { ms -> if (ms % 500f < 150f) hit else 0.02f }

    /**
     * 120 BPM as the capture sees it: the first 50 ms window holds only part of the kick's attack,
     * another part on every beat, and every fourth beat is a quiet hit.
     */
    private fun risingKicks(ms: Float): Float {
        val beat = (ms / 500f).toInt()
        val hit = if (beat % 4 == 3) 0.15f else 0.40f
        return when {
            ms % 500f < 50f -> minOf(hit, listOf(0.05f, 0.12f, 0.19f, 0.24f, 0.30f, 0.36f)[beat % 6])
            ms % 500f < 150f -> hit
            else -> 0.02f
        }
    }

    /** One part of a kick in one window, all of it in the next, then the bed: the shortest a capture can see. */
    private fun shortKicks(ms: Float): Float {
        val beat = (ms / 500f).toInt()
        return when {
            ms % 500f < 50f -> listOf(0.05f, 0.20f, 0.27f, 0.33f, 0.40f, 0.55f)[beat % 6]
            ms % 500f < 100f -> listOf(0.40f, 0.60f, 0.90f, 0.30f, 0.75f)[beat % 5]
            else -> 0.02f
        }
    }

    /**
     * [song], the level at the preset's own volume, through the fork, both gates and both voices
     * with the slider at [volume]: what the toy gets, 60 times a second. With [onset] the beat
     * detector finds one that strong at the start of every beat, and with [ahead] it predicts it
     * that many frames before.
     */
    private fun play(
        mode: TriggerMode, volume: Float, strengthVolume: Float = 1.9f, attackMs: Float = 20f, onset: Float = 0f,
        climax: Boolean = false, ahead: Int = 0, sustain: Float = 0.5f, song: (Float) -> Float
    ): List<Float> {
        val params = ProcessingParams(
            mainVolume = volume, strengthVolume = strengthVolume, gateThreshold = LINE, gateSmoothing = 0f,
            triggerMode = mode, attackMs = attackMs, sustainLevel = sustain, releaseMs = 120f
        )
        val gate = Gate()
        val envelope = EnvelopeProcessor()
        val second = SecondVoice()
        val climaxEngine = ClimaxEngine()
        var isPlayed = false
        return List(FRAMES) { i ->
            // As in the capture loop.
            val now = i * 1000f / 60f
            val own = song(now)
            val input = forkInput(own, heardGateEnergy(own, volume, strengthVolume), strengthVolume)
            val open = gate.process(minOf(input.gate, own), LINE, 0f, 0f, own)
            second.listen(params, fresh = true, missing = false, input.gate, own)
            val isBeat = onset > 0f && i % 30 == 0
            val isPredicted = ahead > 0 && i % 30 == 30 - ahead && (open || second.presetGateOpen)
            val wasPlayed = isBeat && isPlayed
            val isOnset = isBeat && !wasPlayed || isPredicted
            val strength = if (isPredicted) 1.2f else onset
            second.step(now, params, input.gate, own, LINE, isOnset, strength, 120f, wasPlayed)
            val isLate = second.startsLate(now, open)
            val first = drive(
                envelope, open, if (isLate) second.ownEnergy else input.energy, now, mode, second.attackMs(now, attackMs),
                if (isLate) second.ownOnset else if (isOnset) strength else 0f, sustain, second.isPlayedAhead(wasPlayed)
            )
            if (isPredicted) isPlayed = second.startsPresetPulse(now, first > 0f && envelope.triggeredAt(now))
            else if (isBeat) isPlayed = false
            val voice = second.join(now, envelope, first, open)
            // Without the swells that move on their own.
            if (!climax) voice else climaxEngine.process(
                input = voice, energy = input.energy, gateOpen = open || second.presetGateOpen,
                isOnset = isOnset && open || second.presetBeat, onsetStrength = strength,
                currentTimeMs = now, enabled = true, intensity = 0f, buildUpMs = 90_000f, teaseRatio = 0.18f,
                teaseDrop = 0.35f, surgeBoost = 0.5f, pulseDepth = 0f, pattern = ClimaxPattern.Wave,
                pulse = maxOf(voice, second.presetLevel), isHeard = open, peakLateMs = second.peakLateMs(attackMs)
            )
        }
    }

    private fun drive(
        envelope: EnvelopeProcessor, open: Boolean, energy: Float, now: Float, mode: TriggerMode,
        attackMs: Float = 20f, onset: Float = 0f, sustain: Float = 0.5f, onsetAlreadyPlayed: Boolean = false
    ): Float =
        envelope.drive(
            gateOpen = open, energy = energy, isOnset = onset > 0f, onsetStrength = onset, currentTimeMs = now,
            triggerMode = mode, threshold = LINE, thresholdKnee = 0.15f, dynamicCurve = 1.2f,
            binaryLevel = 0.82f, hybridBlend = 0.58f, attackMs = attackMs, decayMs = 375f, sustainLevel = sustain,
            releaseMs = 120f, attackCurve = 0.7f, decayCurve = 1.8f, releaseCurve = 1.3f, spectralCentroid = 120f,
            onsetAlreadyPlayed = onsetAlreadyPlayed
        )

    /** The strongest moment of every 500 ms beat. */
    private fun beats(output: List<Float>): List<Float> = output.chunked(30) { it.max() }

    private fun hits(output: List<Float>): Int = beats(output).count { it > 0f }

    @Test
    fun `played prefire cannot attack again when matching real onset reopens gate`() {
        val beat = lockedDetector()
        val envelope = EnvelopeProcessor()
        val strength = requireNotNull(beat.takePrefire(2950f))
        val predictedPeak = driveOnset(envelope, 2950f, true, true, strength, false)
        assertTrue(envelope.triggeredAt(2950f))
        beat.confirmPrefire(2950f)
        driveOnset(envelope, 2970f, false, false, 0f, false)
        assertEquals(EnvelopeState.Release, envelope.state)

        val (real, realStrength) = beat.process(10f, 3000f)
        val played = real && beat.isPrefiredOnset(3000f)
        assertTrue(played)
        val actual = driveOnset(envelope, 3000f, true, real && !played, realStrength, played)
        assertFalse(envelope.triggeredAt(3000f), "gate reopening must not duplicate a played beat")
        assertTrue(actual < predictedPeak)
        assertEquals(EnvelopeState.Release, envelope.state)
        driveOnset(envelope, 3010f, true, false, 0f, false)
        assertFalse(envelope.triggeredAt(3010f), "suppressed gate edge must still be consumed")

        val (separate, separateStrength) = beat.process(10f, 3060f)
        val separatePlayed = separate && beat.isPrefiredOnset(3060f)
        assertTrue(separate && !separatePlayed)
        driveOnset(envelope, 3060f, true, separate, separateStrength, separatePlayed)
        assertTrue(envelope.triggeredAt(3060f))
        driveOnset(envelope, 3070f, false, false, 0f, true)
        assertEquals(EnvelopeState.Release, envelope.state)
        assertEquals(0f, driveOnset(envelope, 3500f, false, false, 0f, false), 0f)
        assertTrue(envelope.silenceEvent)
    }

    @Test
    fun `closed gate or cooldown rejected prefire leaves real attack playable`() {
        for (gateWasOpen in listOf(false, true)) {
            val beat = lockedDetector()
            val envelope = EnvelopeProcessor()
            if (gateWasOpen) driveOnset(envelope, 2945f, true, true, 1.35f, false)
            val strength = requireNotNull(beat.takePrefire(2950f))
            driveOnset(envelope, 2950f, gateWasOpen, true, strength, false)
            assertFalse(envelope.triggeredAt(2950f))
            val (real, realStrength) = beat.process(10f, 3000f)
            val played = real && beat.isPrefiredOnset(3000f)
            assertTrue(real && !played)
            driveOnset(envelope, 3000f, true, real, realStrength, played)
            assertTrue(envelope.triggeredAt(3000f))
        }
    }

    private companion object {
        const val LINE = 0.25f
        const val FRAMES = 750
        /** Of the output's 0..1: no toy has steps this fine. */
        const val SAME = 0.005f
        /** 50 ms: as early as a beat is played before it comes. */
        const val AHEAD = 3
    }

    private fun lockedDetector() = BeatDetector().also { beat ->
        for (time in listOf(1000f, 1500f, 2000f, 2500f)) {
            assertTrue(beat.process(10f, time).first)
        }
    }

    private fun driveOnset(
        envelope: EnvelopeProcessor,
        time: Float,
        gate: Boolean,
        onset: Boolean,
        strength: Float,
        alreadyPlayed: Boolean
    ) = envelope.drive(
        gateOpen = gate, energy = if (gate) 0.8f else 0f,
        isOnset = onset, onsetStrength = strength, currentTimeMs = time,
        triggerMode = TriggerMode.Hybrid, threshold = 0.14f,
        thresholdKnee = 0.15f, dynamicCurve = 1.2f, binaryLevel = 0.82f,
        hybridBlend = 0.58f, attackMs = 20f, decayMs = 375f,
        sustainLevel = 0.08f, releaseMs = 240f, attackCurve = 0.7f,
        decayCurve = 1.8f, releaseCurve = 1.3f, spectralCentroid = 100f,
        onsetAlreadyPlayed = alreadyPlayed
    )

    private fun process(envelope: EnvelopeProcessor, time: Float) =
        envelope.process(time, 80f, 120f, 0.1f, 100f, 1f, 1f, 1f)

    private fun drive(envelope: EnvelopeProcessor, time: Float) = envelope.drive(
        gateOpen = true, energy = 1f, isOnset = false, onsetStrength = 1f,
        currentTimeMs = time, triggerMode = TriggerMode.Binary,
        threshold = 0.1f, thresholdKnee = 0f, dynamicCurve = 1f,
        binaryLevel = 1f, hybridBlend = 0f, attackMs = 20f, decayMs = 120f,
        sustainLevel = 0.1f, releaseMs = 100f, attackCurve = 1f,
        decayCurve = 1f, releaseCurve = 1f, spectralCentroid = 100f
    )
}
