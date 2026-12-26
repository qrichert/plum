# Plum

A photo in `Downloads` and an identical copy in `Photos/Trip` can
deserve opposite decisions. Plum shows the full path with the media and
remembers a decision for each file. You can work through years of files
a few minutes at a time, even as drives come and go.

This is the design for v0. The first prototype tests playback and the
review controls. It leaves the files on disk untouched.

## Choose what to review

On first launch, choose folders to include and folders to exclude. Plum
saves both lists and their checkboxes. Toggling a folder changes the
selection without removing the folder or forgetting decisions.

- Include files under any checked source once, even when roots overlap.
  Checked exclusions take precedence. Unchecking an exclusion makes that
  part of the tree eligible for indexing again.
- Start with images and videos. Other files are opt-in. Filter by file
  type and size, then order by size, date, path or at random. Largest
  first lets you start where you could recover the most space.
- Start reviewing as soon as files become available. Show progress while
  the index grows. Refresh the index without resetting the queue.

The review selection determines what comes up next. The local SQLite
index remembers what Plum knows across all sources. A disconnected drive
stays in the index, with its files marked offline. A partial scan or an
unreadable directory cannot establish that files are gone.

## Review one file at a time

Give the media the available space. Always show the full path, including
the drive, even when the playback controls fade. Show size, date and
available media details alongside it. Keep the review actions under the
media, in the same place for images and videos.

- **Keep** (`K`) leaves the file in place and hides it from future
  reviews. Browse kept files to return one file, a selection or a folder
  to undecided.
- **Delete** (`D`) marks the file as rejected and advances. The file
  stays where it is until you explicitly move it to Trash.
- **Skip** (`S`) leaves the file undecided and moves it to the back of
  the queue, even across restarts.
- **Undo** (`U`, `Cmd+Z` or `Ctrl+Z`) takes you back to the file and
  reverses the review action, including a skip. Repeat to walk back
  through decisions. Once a file moves to Trash, use the system's
  restore action.

Unskipped files, including new arrivals, come first in the chosen order.
Then come skipped files, oldest skip first. Skipping again moves a file
to the back. A skip needs only a timestamp. Undo restores the previous
position. When all remaining files have been skipped in this pass, stop
and offer **Review skipped files**.

## Play media in place

Fit the whole image or video in the space above the review controls.
Preserve the aspect ratio. A large file must never push the window past
the screen edges. Offer zoom for images.

Start every video paused on its first frame, even if the previous one
was playing. Start muted on first use and remember mute, volume and
playback speed. Pause on the last frame and wait for a decision.

Use QuickTime Player as a visual reference. Float a rounded, translucent
panel over the video, with volume on the left, playback controls in the
middle and secondary actions on the right. Put a thin scrubber between
elapsed time and duration on the second row. Reveal the panel on pointer
movement or keyboard interaction. Keep it visible while a control has
focus or is being dragged.

- `Space` plays or pauses. `M` toggles mute and `F` toggles fullscreen.
- Left and right seek five seconds. Hold Shift to seek thirty seconds.
- `0` through `9` jump to 0% through 90% of the video. Seeking while
  paused shows the requested frame and stays paused.

Keep **Open externally** and **Show in folder** available for every
file, including media that fails to load. For other file types, show the
path and metadata and offer those actions. Offer **Quick preview** where
the system supports it. A missing preview facility needs no setup
prompt. Document viewers are outside v0.

## Compare copies

Look for exact duplicates across the whole known index, including
deselected sources. Keep previously observed copies on disconnected
drives visible as offline. Indicate when a match is based on the last
scan. A partial fingerprint can rule out a match but cannot confirm one.

Mark files with known copies. Expand the marker to see each full path,
decision and availability, with an action to reveal each available copy
in the file manager. **Review copies next** brings undecided copies
forward, then resumes the original queue. This explicit action can visit
a deselected source. Respect active exclusions and leave the saved
checkboxes alone. Never apply a decision to a whole group implicitly.

Index metadata first. Prioritize equal-size candidates, then compare
samples before reading full contents. Shared headers can make a prefix
inconclusive. Measure the value of a second sample against the cost of
seeking on a hard drive.

A file that looks unique today may have a copy on a drive connected
tomorrow. Gradually fingerprint the remaining files too, so both drives
needn't be online together. Save completed work, invalidate it when a
file changes and support pause and resume. Bound memory, CPU and disk
use. Give interactive loading and seeking priority. Similar images and
re-encoded videos are outside exact duplicate detection.

## Refresh without losing decisions

Keep review decisions separate from availability. A decision belongs to
a particular file. Neither its name nor a content hash alone establishes
identity.

- Preserve decisions for unchanged files, including after reconnecting a
  drive. Follow renames and moves when identity is reliable.
- A new copy starts undecided. So does a modified file, a replacement at
  an existing path or a file restored from Trash.
- When identity is uncertain, ask for a fresh review. Never transfer a
  pending rejection to a file that might be a different one.

## Move rejected files to Trash

Keep **Rejected** available across restarts. Group files by drive and
folder, with counts and sizes. Let the reviewer inspect a file again,
return it to undecided, or select files and folders to trash. Include
**Select all**. Show offline entries but keep them out of the action.

Confirm the selected count and size once. Flag groups where this would
remove every known copy. Recheck each file's identity before moving it
to the system Trash. If the file changed or its identity is uncertain,
leave it in place for fresh review.

Remove successful moves from the index. Keep failed moves visible with
the reason so the reviewer can retry. If Trash is unavailable, leave the
file alone. Never delete permanently, empty Trash, or act automatically
on quit or reconnect.

## Technical direction

Build a cross-platform desktop app in Rust. Validate the first player on
Intel macOS with real playback, seeking and rapid file changes. The
first candidate is egui with libmpv. Tauri remains an alternative if the
prototype exposes a problem with playback or the controls.

The prototype must establish how well the player handles the media that
needs VLC today. The final UI toolkit, media format coverage, date
sorting rules, file identity checks across filesystems and choice of
duplicate detection library remain open.
