# FIND BOOM — Automatic response fitting

Design reference for ChloeVibes, both clients:
[`src/auto_lock.rs`](../src/auto_lock.rs) on Windows and
[`AutoLockSupervisor.kt`](../android/app/src/main/kotlin/com/ashairfoil/chloevibes/audio/AutoLockSupervisor.kt)
on Android. The internal name is AUTO-LOCK. See the
[technical reference](TECHNICAL_REFERENCE.md) for the shared signal engine and
output controls.

One button tunes the envelope to the bass that is playing.

## Core principle

**SOUND, not TEMPO.** FIND BOOM measures what the user's own LPF / HPF / BPF lets
through: where the hits stand out, how fast they slam, how long they ring. It has
no use for the beat or the BPM and never writes a tempo setting. The same boom in a
slower song gets the same envelope. With the filter on Full it brings Bass Drum's
own LPF (120 Hz), so hats and voices are trimmed out.

## The line

The gate's own level of the last 4 to 8 seconds is run past every threshold from
10 % to 96 %, with the gate's own hysteresis. A line is usable when it opens at
least five times, at most five times a second, with rests of 120 ms or more, and is
open no more than half the time. The threshold becomes the middle of the widest
range in which moving the line changes nothing: there it opens once on every bass
hit and stays shut on everything weaker. Two such ranges are ranked by
`width * closed_share^2`, so a bass drum beats the drone under it.

If there is no such range, or the hits peak below 30 %, nothing is written and the
button says NO LOCK.

## The curve

The level after each opening is laid over the others; the median is the hit. From
its peak down to the first quiet moment it is compared with the envelope's own
curves, and D, S, R and the bend of the decay become the ones that lie closest (least
squares). Of two that fit alike the shorter one that comes to rest wins. S stays at
50 % or below, so a held note still throbs. A stays at the instant peak (20 ms)
unless the sound itself takes 120 ms or more to swell.

## Architecture

The supervisor reads the gate's level (before INPUT VOLUME), the band energies
and the centroid of each fresh frame, then moves a selected set of existing
settings through a 1.5-second glide. It does not add a stage to the shared
Rust/Kotlin DSP chain. Both clients test the same table of hits against the same
fitted numbers. Their gate levels are scaled differently (Android follows the
rolling peak), so each fits its line on its own scale.

## Parameter limits and rollback

The fitted fields are frequency focus, trigger parameters, envelope timing
and curves, output slew, gate threshold, and gate smoothing. A fit sets
auto-gate to zero and disables Climax to isolate the boom response. It does
not adjust `strength_volume`, `min_vibe`, `max_vibe`, device
multipliers, Climax intensity/cycle parameters, or timing delay.

**INTENSITY** is how hard a plain hit lands: `output_gain`, read as what it makes of
one (`boom_intensity_of`). A hit's strength is measured as the sound crosses the line,
before its peak, so a lock at unity gain came out low. A lock therefore puts the gain
at the remembered INTENSITY, 80% until the user moves it. `max_vibe` still has the last
word, moving INTENSITY keeps the lock, and Revert brings the old gain back.

`main_volume` (Input volume) is the trigger's sensitivity and does not set
strength. The gate threshold is fitted at the preset's own volume, so a fit
returns the slider there. A slider at 0 stays at 0, so a fit never wakes a
silenced toy. Revert restores the earlier position.

The trigger is always the boom one (Hybrid, `binary_level` 0.88, blend 0.70, slew
30 ms). Output mapping and per-device limits apply after the fitted envelope.

## State machine

```
IDLE --press--> LISTENING (>=4s valid audio within a 30s budget;
                            RMS fallback frames do not count as valid audio)
      --clear hits-----> COMMIT (enums immediately, floats glide 1.5s)
                          -> LOCKED (score shown on the button)
      --none in 30 s---> NO_LOCK (honest message, nothing written)
LOCKED --revert--> restore pre-lock snapshot (one press)
LOCKED --keep----> dissolve lock into normal settings (explicit consent)
LOCKED --manual fitted-parameter change or preset click--> lock cancels itself
```

The snapshot includes auto-gate, the Climax enable flag, and preset name as
well as the fitted numeric parameters. Revert restores those values; Keep
applies the final fitted target even if the glide is still running. Revert
and Keep remain available while retrying, after a failed retry, or after
cancelling that retry. An initial cancelled listen has no changes to revert.
Manual takeover leaves the current edited values in place and ends the
autosave snapshot guard.

## Estimator (rolling ~8s, time-based, deduplicated frames)

The host supplies a fresh-capture flag; identical newly captured spectra
still count, while repeated UI reads do not. Valid listening time counts
adjacent valid frames at most 100 ms apart and excludes time before the
current listen. Missing callbacks cannot count as a long stretch of music.

Hits with 10 points of room or more commit after 4 seconds; narrower ones wait for
the full 8. Moving the filter while it listens starts the listen over. Thirty seconds
are long enough to press the button in an intro and have it lock when the bass comes in.

"BOOM NN%" is how clearly the hits stand out: 50 % plus the room around the line, full
at 20 points. It is not a percentage of correct beats.

## Implementation requirements

1. **Persistence guard:** eframe auto-saves Settings. While a lock is active,
   `save()` must persist the PRE-LOCK snapshot values for whitelisted fields,
   so a crash/quit can never silently make a lock permanent.
2. **Preset race:** preset application is a complete snapshot write — it must
   hard-cancel the lock and its glide, and invalidate the revert snapshot.
3. **attack_ms honesty:** any attack < 50ms takes the engine's instant-peak
   fast path. Write 20ms once; do not pretend finer control exists.
4. **Centroid compensation must use the engine's exact linear formula**, not a
   log-scale normalization.
5. **Time-based rings, not frame-count** — update() cadence is not a
   guaranteed 60Hz.

## Current scope

FIND BOOM is a one-shot tuner. It does not automatically re-lock when a song
changes (press it again), pull a bass drum out of a drone that never lets go, calibrate timing delay, fit Climax parameters,
save custom presets, or learn preferences. Those capabilities are possible
extensions, not features of this implementation.
