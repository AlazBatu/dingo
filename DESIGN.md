# Dingo design standard

This is the bar for every screen in Dingo. It covers the web UI in `crates/dingo-cli/src/web/index.html`, which the desktop app also shows.
`crates/dingo-cli/tests/design_contract.rs` enforces the parts a machine can check. People and agents enforce the rest.

## The feeling

A well-made instrument on a quiet desk. A developer uses it for hours, often in a dim room, next to a terminal.
It should feel **calm, exact and warm**: nothing shouts, everything lines up, and the dingo is the one friendly thing in the room.

If a screen could belong to a 2015 phone app or a generic admin template, it is not finished.

## Five principles

1. **Purpose before paint.** Say in one sentence what the person came to this screen to do. Remove whatever does not serve it, even if the data exists. A tidy table of useless rows is still useless.
2. **Written for a person.** Every word on screen makes sense to someone who has never read the code. No storage terms, IDs, enum names or raw errors.
3. **One of each.** One button, one field, one menu, one window. If a new part looks almost like an existing one, use the existing one.
4. **Depth comes from light.** Surfaces are told apart by tone, a lit top edge and a soft shadow. Lines only separate rows.
5. **Teal is rare.** It is the color of the logo. It marks the current choice, the single main action and work in progress. When everything is teal, nothing is. The dingoes' own colors never leave their tiles.

## Surfaces

| Token | What it is | Use it for |
| --- | --- | --- |
| `--desk` | The window itself | Behind everything, and under the sidebar |
| `--sheet` | The page on the desk | The main area, the side panel, settings |
| `--card` | Something lying on the page | Cards, menus, windows, the message box |
| `--raised` | Something picked up | The thumb of a selector, a toast |
| `--fill`, `--hover`, `--active` | Washes | Fields and quiet buttons, pointer over, selected |

Washes are transparent, so they work on any surface. Do not invent a new gray.
Never put a card inside a card. Use space, or a line between rows.

Elevation is a token, declared once per element: `--control` for buttons, `--shadow-card`, `--shadow-pop` for menus, `--shadow-window` for windows. Do not add a border under a shadow.

## Color

- `--text` for what matters, `--text-2` for body, `--muted` for support, `--faint` for captions. All four reach 4.5:1 on desk, sheet and card in both themes.
- `--accent` fills the one main action. `--accent-text` is teal as text: links and work in progress. `--focus` is the keyboard ring. A button is lit from above, so its label has to reach 4.5:1 on the lighter top edge too, also under the pointer.
- `--amber` means something waits for the person: an approval, a branch ready to merge, a limit that runs low. It is a state, never a button.
- A palette from Settings replaces the token values, never the tokens. It names eleven colors and `tonesOf()` works out the rest, moving a text color until it reaches 4.5:1. Never use a palette's color directly.
- Red means failure or destruction, green means success. Never decoration. Green leans to yellow so that it does not read as teal.
- Color never carries meaning alone. Pair it with a word or a drawn icon.
- An error is a calm card with a red icon and normal text. It is not a red wall.

## Type

System sans for everything people read. Monospace only for code, paths and commands.

| Token | Size | Role |
| --- | --- | --- |
| `--t1` | 12 | Captions and counts. Nothing is smaller. |
| `--t2` | 13 | Controls, menus, secondary text |
| `--t3` | 14 | Body |
| `--t4` | 15 | Conversation and the start of a row that matters |
| `--t5` | 17 | Page bar and window titles |
| `--t6` | 24 | Page headings |
| `--t7` | 30 | The start screen only |

Weights are 400, 500 and 600. Headings tighten slightly (`-.012em` to `-.024em`). Numbers that change use `tabular-nums`.

## Shape and size

- **Three control heights:** `--ctl-sm` 28, `--ctl` 32, `--ctl-lg` 40. There is no fourth. Only a button with the words of an agent grows: it wraps instead of leaving its box or squeezing the text beside it.
- **Corners:** `--r0` tags, `--r1` controls and rows, `--r2` blocks, `--r3` cards and menus, `--r4` windows and the message box. A nested corner is the outer corner minus the padding.
- Space inside a group is at least half the space around it. The usual steps are 4, 6, 8, 12, 16, 20, 24.

## Which part to use

| You need | Use | Not |
| --- | --- | --- |
| The main action | `.btn-primary`, one per view | Two filled buttons side by side |
| Any other action | `.btn-secondary` | Bare text that happens to be clickable |
| A minor action in a row | `.quiet-btn`, or an action that appears on hover and on focus | Three buttons on every row |
| An icon action | `iconButton(cls, name)` with an `aria-label` | `×`, `▾` or an emoji typed as text |
| One of a few options | `.segmented` or `.tabs` | An underline, or loose chips |
| A choice that changes what gets built | `.choice` cards with what each one leads to, and a `.diagram` when places or links change | A bare list of labels |
| On or off | `.switch`, applied at once | A checkbox with a Save button |
| Text or a choice | A plain `input`, `select` or `textarea` in a `.field` | A new field style for one page |
| A short list of choices | `.menu-pop` or `.pop` | A window |
| A task that needs focus | `openModal()`, title on top and actions bottom right | A new overlay |
| To change something that is in the chat | `startChange()`: the message box where the message stands, what will go faded below it, and one line in `--muted` that can be sent away for good (Settings, Features) | A window, a red warning |
| Something that is done and can be taken back | It happens at once, and `toast()` offers "Undo" | A question before it |
| Something irreversible | A window that names the thing, with `.btn-primary.danger` | "Are you sure?" |
| A list of things | Rows with a line between them, the whole row clickable | A table, unless people compare columns |
| Expandable detail | Native `details` | A custom triangle |
| Words that are not final yet, in a text box | `.live-words` in `--muted` after the typed text, through `liveWords()`. They are not part of the value, and screen readers do not hear them | A value that changes by itself |
| A sent message that has to wait | Its own bubble in the chat, with what it waits for under it. It stands there from the first frame, and it is the only copy | A list or a counter in another place |
| A sent message that Dingo refused | Its words back in the empty message box, and the reason in a `toast()`. When the box has other words by then, its bubble stays with "Not sent" under it | "Not confirmed", which is for a lost answer |
| A chat that is read from its newest line | A `.from-end` box with `keepEnd()`: position 0 is the newest line, and the browser holds it | Code that scrolls to the end after a redraw, or that guesses from the position whether somebody has scrolled |
| A list that can hold a whole day | `fillChat()`: the page has what is in view and 1000 px around it, the rest are gaps of the same height. Reach a message with `showMessage()`, search with "Find message" (⌘F) | Every row on the page, or a "Load more" button |
| Something that runs on while its own place is out of sight, such as the open microphone | `.running-sign`: at the bottom in the middle, on every page and above settings. It names the place and leads there, and has one button that ends it. It is gone where the place itself shows the state | A toast that goes away, or work that ends because somebody looked elsewhere |
| News that can wait, at a page in the sidebar | `.status-dot` in its plain gray, before the count, with its words for the pointer and for screen readers. It goes when the news was on the screen | A number: that counts only what waits for an answer |
| A page of the project that runs | `runPage()` in the file preview: a picture of a browser of its own that takes the mouse and the keys. `pageBar()` has its buttons and one short line, and a message of the page is a `.file-marks` form below it | A frame with scripts in Dingo's own page, or a note that sends people elsewhere |
| Notes that go to the agent in one message | `notesFoot()` and `sendNotes()`, as in the file preview and the diff | A second list, field or message format |

## A page

1. The page bar holds the title. A tool row below holds search on the left and the main action on the right.
2. Content is centered: 720 for reading and settings, 760 for conversation, 1040 for card grids.
3. The first thing under the bar answers the question the person came with.
4. Every page has four designed states: full, empty, loading and failed. An empty page says what belongs there and offers the first step.
5. It works from 900 wide, the smallest window of the app. Nothing is cut off there. Narrower is out of scope: Dingo has no phone or tablet view.

## Motion

Motion shows where something came from. Hover and press take 120–150 ms, menus appear at once, windows rise 6 px over 280 ms with `--ease`.
A line in `--accent-text` brings a sent message to its place. It comes loose from the upper edge of the message box, runs to the right corner and on to the message, parts there, draws one half of the outline each way and closes on the left; then the words appear inside while it fades. This is `sendOff()`. It takes 0.7 s and is the one long motion, because the person has to see where their words went. An edited message is drawn from the box in which it was edited.
The message has its place from the first frame, also for a screen reader, so nothing else moves, and typing goes on. A message taller than the view stays open at the end that is out of sight. Whatever goes wrong on the way, the message is there.
Buttons press to `.96`. Name the properties that change. Under reduced motion, keep only fades; a sent message is then simply there.

## Words

- Buttons start with a verb: "Add note", "Delete note", "Try again".
- Sentence case everywhere. No "OK", no "Oops", no exclamation marks.
- Errors say what happened and what to do. The raw text goes under Diagnostics.
- Say "7 days ago", "21.4 s", "1 run".
- Translate before you show:

| The code says | The screen says |
| --- | --- |
| gotcha, observation, handoff | Nothing. Show the note itself. |
| `toolu_01Fsf4…`, `pid 38108` | Nothing. Keep it in Diagnostics. |
| pinned, priority | Kept at the top, Loaded first |
| crash recovery: direct CLI process is no longer alive | The agent stopped unexpectedly. |

## Before you call a screen done

- [ ] I can say its purpose in one sentence, and everything on it serves that.
- [ ] Someone outside the project would understand every word.
- [ ] I looked at it with **real data**, in dark and in light, at 1360 and 900 wide.
- [ ] I saw it empty, loading and failed.
- [ ] There is one filled button at most.
- [ ] I reached and used everything with the keyboard, and could see where I was.
- [ ] I added no new color, size, height or component. If I had to, I changed this file first.
- [ ] `cargo test -p dingo-cli --test design_contract --test web_ui_contract` and `python3 crates/dingo-cli/tests/workspace.py` pass.

## Changing the standard

The standard may change; it may not drift. Change the token or the shared part so every screen moves together, update this file in the same commit, and say why.
Do not widen `design_contract.rs` to let one screen through.
