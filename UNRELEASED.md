# Unreleased

- Instant replay uses less GPU on still and high-refresh screens. It samples at the selected frame rate and holds unchanged pictures without encoding duplicates. Manual recordings still encode every frame.
- Capture no longer forces spatial adaptive quantization on every preset. This reduces 3D engine use and can change how detail is distributed at a given bitrate.

