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
