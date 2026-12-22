# ChloeVibes 1.9.0: in sync, and as hard as you like

Bluetooth headphones play your music a moment late, so the toy used to get there first. Now you can line them up by ear, on both apps.

## Metronome and Toy later (Windows and Android)

- Press **Metronome**: one boop every half second, one short pulse on the toy for each.
- If you feel it before you hear it, raise **Toy later** until the two land together. It goes from 0 to 500 ms in steps of 10. Bluetooth headphones often need 150 to 250 ms.
- Your own preset comes back when the metronome stops, and the new delay stays.
- Android remembers one delay for Bluetooth sound and one for speaker or wired sound, and switches by itself.
- Stop never waits. It goes straight to the toy.
- On Android it is the **SYNC** card. On Windows it is the **Metronome** button at the top, which also holds the test grooves.

## Intensity, next to FIND BOOM (Windows and Android)

- Sets how hard the hits land. FIND BOOM lands at 80% the first time and at your own setting after that. Before you press it, the slider shows how hard the current preset hits.
- At 100% the hits run at full output for as long as the boom lasts. Your Ceiling still has the last word.

## Good to know

- ChloeVibes hears your music live, so the toy can wait for the sound but cannot start ahead of it. If you feel it after you hear it, leave Toy later at 0.
- After FIND BOOM the hits land harder than in 1.8.0. Start with a low Ceiling.
- Checked with the automated tests on both platforms. The new strength and the metronome have not had a long session on a real toy yet. Tell us how it feels in [Issues](https://github.com/coldbricks/Chloe-Vibes/issues).
- The Windows app is not code-signed, so SmartScreen may warn you the first time.

## Downloads

| Platform | File |
| --- | --- |
| Windows x64 | `ChloeVibes-windows-x64.exe` |
| Android 8.0+ and Quest | `ChloeVibes-android.apk` |
| Android 8.0+ and Quest, optimized | `ChloeVibes-android-release.apk` |
| Checksums | `SHA256SUMS.txt` |
