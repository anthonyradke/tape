# Unreleased

- Instant replay can keep other monitors as well as the main one (Settings, Video, "Also keep"). Save clip then saves from the monitors picked under "Save from" in Settings or the Alt+Z panel, and new keys, unset by default, save from one monitor or from all of them. Each monitor kept costs as much GPU work and RAM as the main one.
- Settings has a performance test (General, Test performance). It runs a GPU load that stands in for a game with replay off, then on, then with each other monitor added, and shows how much frame rate the load lost at each step, how busy the GPU and its encoder were, and whether capture kept up. It takes about a minute and empties the replay buffer.
- Clicking Update twice, or in Settings and the tray at once, starts one download instead of two.
- Checking for updates or downloading one gives up after a while on a stalled connection, instead of leaving Update stuck until tape restarts.
- When the disk can't keep up with a recording, the file now ends cleanly where it fell behind, instead of having a stretch of broken picture and missing sound at the end.
- A settings file another program has open for a moment at sign-in is read again, instead of being replaced with the defaults.
- Saving a trim twice at once, as with a double click, makes two copies instead of one broken file.
- Stopping a long recording on a slow drive no longer gets the engine restarted as unresponsive, which lost the replay buffer and could leave the file unfinished.
- The gallery waits until a stopped recording is fully saved before showing it, so repairing, renaming or deleting it can't happen mid-save.
- When a recording splits into a new file (a monitor or GPU change), the "recording stopped" sound no longer plays while it carries on.
- Starting a recording or saving a clip on a slow or spun-down drive no longer stalls capture or restarts the engine, and saved clips and recording fragments are synced to disk for power-loss safety.
- Repairing a damaged recording no longer truncates footage past a damaged fragment, and trimming handles edit lists, large sample tables and ultra-wide shared copies safely.
- Quitting or installing an update now waits for clips being saved and recordings being finished, and stale temporary files are cleaned up automatically.
- Active recordings are matched case-insensitively on Windows so the gallery never treats a live recording as unfinished, and settings, stars and share links are backed up and retried instead of wiped on a brief read lock.
- Fixed player and gallery bugs: holding Delete no longer wipes multiple clips, Esc cancels renaming instead of saving, async trim/rename/repair no longer reopen a closed player, rapid settings changes are queued, and Esc is released if the overlay window closes.
- Hardened the share worker against post-commit retry failures, misconfigured quotas, orphaned multipart uploads and malformed requests.
