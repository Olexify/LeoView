<img src="docs/icon.png" width="128" alt="LeoView icon: an amber glass lion">

# LeoView

A fast native viewer for pictures, videos and music on Windows. One window, no edit mode.

![A picture with the ribbon and toolbar at the bottom](docs/ribbon.jpg)

- **Drag** to select, then pick from the popup: crop, save, copy, zoom or pixelate.
- **Zoomed in**, dragging moves the picture. Ctrl+drag or right-drag selects.
- **Ctrl+S** saves a tagged copy (`name_crop.jpg`, `name_edit.jpg`) and never overwrites.
- **Bottom edge**: a ribbon with the folder's pictures and a toolbar slide in when the mouse comes near and leave with it. Right-click either one to choose when and how they appear, or to export and import your settings.
- **Same order as the folder**: pictures follow the sorting of the open Explorer window, else the name.
- **Videos** play right in the window: time line, volume, speed, frame by frame, full screen. Rest the mouse on the speed number for a ruler you can drag or scroll (a click goes back to 1×). At the sides wait buttons for 10 seconds back or on, and the volume at the right edge. A video you open starts at once, and goes on where you left it while LeoView is open. Space plays and pauses, Left and Right go to the previous or next file, Shift+Left and Right jump 5 seconds, with Ctrl 10, Ctrl+S saves the current frame as a picture. Windows does the decoding, so MP4, MKV, MOV, WebM, AVI and WMV work out of the box. HEVC and AV1 need the matching video extension from the Microsoft Store; what Windows cannot decode opens in another player you have.
- **Music** plays with its cover, title and artist: MP3, M4A, FLAC, WAV, OGG and more, again decoded by Windows. When a song ends the next one in the folder starts.
- **Delete** moves the file to the Recycle Bin, Shift+Delete asks and then deletes it for good. Ctrl+Z right after Delete brings the file back. Both can be changed in the settings (right-click the toolbar).
- **HEIC and AVIF photos** open without any add-on, also when a phone or messenger named them `.jpg`. Camera RAW shows the picture the camera stored in the file.
- **Many formats**: JPG, PNG, GIF, WebP, HEIC, AVIF, JPEG XL, JPEG 2000, PSD, SVG, TIFF, EXR, HDR, Apple ICNS, camera RAW and more.
- **True colours**: colour profiles inside pictures (Display P3, Adobe RGB, CMYK, wide-gamut PNG) and the profile Windows has for your screen are both used.
- **Every format has its own colour and tag**, in the ribbon and, after `--register`, on the thumbnails in Explorer. Videos also get a play mark, music a note.
- 13 filters and 8 sliders (E), undo and redo, photo info, GIF playback, slideshow (S), full screen.
- Right-click or the menu key for the menu, F1 for every shortcut.

| Drag, let go, pick | Filters and sliders |
| --- | --- |
| ![A selection with its popup menu](docs/select.jpg) | ![The filter row under a picture](docs/filters.jpg) |

Videos play in the same window:

![A video playing with its control bar: time line, volume, speed, full screen](docs/video.jpg)

## Build

Needs Windows and Rust (MSVC toolchain).

```powershell
cargo build --release
```

This makes `target/release/leoview.exe`, a single file. `leoview.exe --register` adds it to "Open with" and puts the format tags on Explorer's thumbnails for the current user, `--unregister` removes both.

Settings are in `%APPDATA%\LeoView\settings.txt`.

## Licence

[MIT](LICENSE). The libraries inside the exe keep their own licences; they are listed in `THIRD-PARTY-LICENSES.txt` with each release.
