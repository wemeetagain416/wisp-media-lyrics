# Media + Lyrics for Wisp

Wisp's Media plugin, plus the song's synced lyrics: in a dock card, in a wide
bar floating over the dock, and in a window with every line. It isn't made or
endorsed by Wisp, Spotify or LRCLIB.

## Install

1. In Wisp, open **Settings > Plugins** and turn off or remove **Media**, so you don't see it twice.
2. Select **Open plugins folder**, and copy the `media-lyrics@wemeetagain416` folder into it.
3. Turn on **Media + Lyrics**.

To update, turn it off, quit Wisp, replace the folder, start Wisp, and turn it on again. Your settings stay.

## What it shows

- **Media card**: album art, title, artist and buttons, the same as Wisp's Media plugin.
- **Song position**: rest the pointer on the media card, then drag or click the bar in Wisp's popup to move the song, if the player allows it.
- **Lyrics**: the line being sung, in the style you choose. A line too long for its place is shown in parts. A ♪ stands for a stretch without words. Lyrics hide when a song has no synced ones.
- **All lyrics**: click the lyrics card or the floating bar. The window follows the song. Click any line to move the song there, if the player allows it. Scroll freely; it goes back to the song after 4 seconds. Esc closes it.

The floating bar sits just above the dock. Drag it anywhere, and right-click it to
put it back. It hides while the song is paused, while Wisp's launcher is open and
behind full-screen apps.

On a side dock, cards have no room for text, so use the floating bar there.

Wisp's own cards have one width. For a wide dock card, the plugin asks for blank
room next to a small lyrics icon and writes the words over it. To find that icon it
looks at the dock's strip of the screen. For a song without a cover it also looks at a
few pixels of the popup, to know that it is the song's. Nothing it sees is saved or sent. If it can't find the icon, the card goes back to Wisp's normal width.

## Settings

| Setting | What it does |
| --- | --- |
| Media layout | Full, cover and buttons (no room kept for the title), or a compact cover |
| Show lyrics as | Dock card: one line, or current and next. Floating bar: one line, current and next, or carousel |
| Lyrics width | Normal to Widest, for the dock card and the floating bar |
| Show lyrics for | Any music player, or Spotify only |
| Lyrics delay | Shows lyrics up to 3 seconds later, or earlier with a minus |
| Show Wisp's popup on hover | The song's details, and the bar to move it, when the pointer rests on a card |

## Where the lyrics come from

[LRCLIB](https://lrclib.net), a free and open lyrics database that needs no
account. The plugin doesn't sign in to Spotify or use its service: Windows
tells it what is playing.

About a second after a song starts, its title, artist, album and length are
sent to LRCLIB. Nothing else is. Lyrics it finds are kept in the plugin's own
data folder (up to 500 songs), so a repeat needs no new lookup. Removing the
plugin in Wisp deletes them. The lyrics belong to their owners; they are for
your own use, so don't publish the saved files.

## Build

On Windows with [Rust](https://rustup.rs):

```powershell
cargo test
cargo build --release
```

Put `target\release\wisp-media-lyrics.exe`, `plugin.toml` and `icon.png` in a
folder named `media-lyrics@wemeetagain416`.

## License

[MIT](LICENSE). Based on the [Media plugin](https://github.com/SumirSeth/wisp-plugins/tree/main/plugins/media) by Sumir Seth.
