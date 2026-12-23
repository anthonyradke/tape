# Unreleased

- Instant replay uses less GPU on still and high-refresh screens. It samples at the selected frame rate and holds unchanged pictures without encoding duplicates. Manual recordings still encode every frame.
- Capture no longer forces spatial adaptive quantization on every preset. This reduces 3D engine use and can change how detail is distributed at a given bitrate.
- Instant replay can now keep several monitors. Choose extra screens under Settings > Video > Also keep, then pick which ones to save in Settings or the Alt+Z panel. Each extra screen uses more GPU and memory.
- Settings > General > Test performance shows how much replay affects frame rate and GPU use on each monitor. The test takes about a minute and clears the replay buffer.
- Saving clips and finishing recordings on slow drives is more reliable. The gallery waits for files to finish saving, and repairing a damaged recording can recover footage beyond a broken fragment.
- Fixed problems with trimming, renaming, reading settings at sign-in, and updates getting stuck on stalled downloads.
- Updated dependencies flagged by the security audit.

