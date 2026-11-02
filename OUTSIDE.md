# Parker from the outside

How another program can see what Parker has open and bring a note to the front,
without a plugin API. The MX Keypad's Parker page (in the `mkeypad` repo) is built on
these two things: a key per open tab, colored by the tab's state, that opens its note
when pressed.

## Reading the open tabs

Parker writes its session to `~/Library/Application Support/Parker/session.json`
(the dev build: `…/Parker-dev/`). It is rewritten, debounced, whenever the open notes,
the focus, the layout or the theme change, and when an open note's status changes.

```json
{
  "open": ["inbox.md", "backlogs/heyho.md", "/Users/me/Desktop/todo.txt"],
  "active": "inbox.md",
  "theme": "parker-night",
  "theme_bg": "#000000",
  "layout": { "…": "the split tree, frontend-owned" },
  "focused": "g2_0y28x",
  "status": { "inbox.md": "dirty", "backlogs/heyho.md": "conflict" }
}
```

- `open`: every open note, in the order they were opened. A note in the notes folder
  is named relative to it; a file from outside the folder is named by its full path.
  Drafts (new notes with no file yet) are left out.
- `active`: the note in front, in the focused pane.
- `theme_bg`: the current theme's editor background, if you want to match it.
- `status`: only the open notes that aren't simply saved, with the state their tab
  dot shows (`workspace.tabStatus`), in its colors (`.tab-dot` in `App.css`):

  | Status     | Means                                                | Dot    |
  |------------|------------------------------------------------------|--------|
  | `error`    | a read or write failed, or the file is gone from disk | red    |
  | `conflict` | the file changed on disk while you were editing      | purple |
  | `unseen`   | text arrived from outside and hasn't been read       | amber  |
  | `dirty`    | your own typing, not yet written                     | cyan   |

  A note not listed is saved (the dimmed green dot). Parker never reads `status`
  back: it is there only for readers outside it.

The notes folder is `notes_dir` in `settings.json`, next to the session; when that is
null or empty, it is `~/Documents/Parker` (`~/Documents/Parker (Dev)` for the dev build).

Read-only, please: Parker owns the file and rewrites it whole (written to a temp file,
then renamed, so a reader never sees half of it).

## Going to a note

```bash
open -a Parker ~/Documents/Parker/inbox.md
```

Parker handles it as a file the OS asked it to open (`parker://files-opened`), the same
path as a double-click in the Finder:

- already open in a tab: Parker comes forward with that tab selected, in whichever
  pane holds it. One note, one editor: it is never opened twice.
- open in a note window of its own: that window comes forward.
- not open yet: it opens as a new tab at the end of the focused pane.

There is no URL scheme for this; the `parker://` names in the code are internal events
between Rust and the frontend.
