# Unreleased

- Search Clips by game or filename with Ctrl+F or /. Sort by size, date or name, see how much space the results take up, and find unfinished recordings you can repair.
- Change playback speed in the player's More menu. Jump between recording markers with `[` and `]`.
- Step through frames with `,` and `.` at the video's own timing, including where a replay held one frame for several ticks.
- Large libraries open and filter faster. The gallery checks for unfinished recordings in the background and loads thumbnails near the visible rows. Fixed black thumbnails after seeking.
- Stars stay in sync between the main window and the overlay. If you edit the library in one window during playback in the other, the gallery refreshes when you close the player.
- Changing capture settings no longer scans the library. Switching folders clears the previous gallery immediately.
- The standalone share converter rejects incomplete ranges and refuses to overwrite existing files.
- Simultaneous saves keep both files under separate names. Interrupted trims and conversions no longer block a retry.
- Saving from several monitors keeps the same moment on each, even when the first file takes a long time to write.
- Recording keeps the last bit of delayed audio. An immediate restart picks up pending video and audio settings.
- The replay timer no longer scans the full buffer. Saving a long clip spends less time blocking capture. Trimming and sharing long recordings use less memory.
- Capture recovers from more display errors and keeps running during slow recording name checks and Steam game lookups.
- Sharing a selection skips the full video's thumbnail. Re-sharing a selection creates a fresh link if the old one could show an unrelated frame. Existing links stay live until you delete them or they expire.

