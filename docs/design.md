# Design

**Why.** Follow a song's lyrics at a glance in the dock, without opening Spotify.
Everything must be free and break nobody's terms.

**Approaches.** (A, chosen) a second card beside Media, keeping title and artist.
(B) lyrics in place of the title and artist: less room, and the song's name is lost.
For the words: Spotify has no public lyrics API, and the workarounds use a login
cookie, so they're out. LRCLIB is free, open and needs no account.

**Limits from Wisp 1.0.** A card has one width, about 146 DIPs of text, with a large
row and a small one. The small row reads as "next", so it holds the next words.
Wisp draws a divider between sections, so several cards can't pass for a wide one.
Blank buttons in one section have no dividers, so they make the room, and a
see-through window writes the words there. A plugin isn't told where its card is:
`marker.rs` finds the card's icon on screen. A plugin may use 128 MB, so its
windows draw without the graphics card.

| File | Job |
| --- | --- |
| `main.rs` | Talks to Wisp, builds the cards |
| `media_source.rs` | What Windows says is playing, and moving the song |
| `clock.rs` | The song's position between reports |
| `display.rs` | When to look up, retry, wait and hide |
| `lookup.rs`, `http.rs` | LRCLIB, saved lyrics, waiting when asked to |
| `lyrics.rs` | Reads LRC, splits long lines to fit |
| `ui.rs`, `fonts.rs` | The words on the wide card, the floating bar and the lyrics window |
| `marker.rs` | The wide card's icon, and finding it |

## Staying over the dock

The window with the words is owned by Wisp's dock window. Windows keeps an owned
window in front of its owner, and Wisp brings the dock forward each time one of its
popups updates, which would otherwise cover the words for a moment. The window
reaches over the whole card, icon included, so the card has one highlight, and it
passes right-clicks on to the dock.

That order is only kept from the moment the dock is next brought forward, so the
plugin also checks it whenever it looks at the dock, and keeps the dock as the owner
while a full-screen app hides it.

## Dragging the bar in the popup

Wisp draws the popup and tells its plugin nothing of the pointer there. An
invisible window, owned by the popup, lies over the bar and takes the pointer.
It draws nothing: during a drag the plugin sends Wisp the media card with the
time under the pointer, so Wisp's own bar and time follow. The player hears of
it once, when the button is let go.

The popup is found by its class and name, and is the song's if it has the size
that Wisp gives the song's card. Without a cover other plugins' popups can have
that size too, so the bar's knob must also be where the song is. If a later Wisp
changes the popup, the bar can't be dragged and all else stays the same.

Wisp closes the popup once the pointer is off it, so the pointer stays within it
until the button is up.
