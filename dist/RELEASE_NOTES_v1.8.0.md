# ChloeVibes 1.8.0: tuned to the sound of the bass

FIND BOOM now listens to how the bass sounds instead of how fast the song is. Input volume does one job. And you can watch the music move behind the threshold.

## FIND BOOM (Windows and Android)

- One press listens to what your LPF / HPF lets through and puts the threshold where the gate opens once per bass hit.
- Attack, decay, sustain and release follow how those hits slam and ring, so a pulse hits hard, dies away with the bass, and leaves real silence before the next one.
- Tempo plays no part in it. TAP TEMPO stays its own tool.
- If no bass hit stands out, it says NO LOCK and changes nothing. Press it when the bass is in. Revert takes you back.

## Input volume is sensitivity (Windows and Android)

- It sets how easily the music fires a hit, and never how hard a hit lands. Turned up, the quiet hits come in too, softly. At 0 there is silence.
- For more strength use Gain and Ceiling. Double-click the slider for the preset's own value.

## A live wave behind the threshold (Windows and Android)

- See what the gate hears, moving with the music. Under the line it stays dim and does nothing. Over the line it lights up, and a beam marks every hit.
- Threshold 0% holds the gate open, 100% closes it.

## New Windows interface

- Cockpit-style layout with a readable light theme, a meter for each device, and controls that wrap cleanly in a small window.
- The meters show what the app sends. They do not confirm that a device received it or moved.

## Android and Quest

- On Quest the app captures the headset's own system audio through Android's playback capture, and keeps listening when you switch windows. The headset asks for permission first.
- One tap reconnects the last toy you chose. It never connects by itself.

## Good to know

- FIND BOOM and Input volume behave differently from 1.7.0, so your favorite settings may need a second look. Start with a low Ceiling.
- Checked with the automated tests on both platforms. The new FIND BOOM has been tuned against recorded music and a model of the motor, and has not had a long session on a real toy yet. Tell us how it feels in [Issues](https://github.com/coldbricks/Chloe-Vibes/issues).
- The Windows app is not code-signed, so SmartScreen may warn you the first time.

## Downloads

| Platform | File |
| --- | --- |
| Windows x64 | `ChloeVibes-windows-x64.exe` |
| Android 8.0+ and Quest | `ChloeVibes-android.apk` |
| Android 8.0+ and Quest, optimized | `ChloeVibes-android-release.apk` |
| Checksums | `SHA256SUMS.txt` |
