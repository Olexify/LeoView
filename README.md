<img src="docs/icon.png" width="128" alt="LeoView icon: an amber glass lion">

# LeoView

A fast native image and video viewer for Windows. One window, no edit mode.

![A picture with the ribbon and toolbar at the bottom](docs/ribbon.jpg)

- **Drag** to select, then pick from the popup: crop, save, copy, zoom or pixelate.
- **Zoomed in**, dragging moves the picture. Ctrl+drag or right-drag selects.
- **Ctrl+S** saves a tagged copy (`name_crop.jpg`, `name_edit.jpg`) and never overwrites.
- **Bottom edge**: a ribbon with the folder's pictures and a toolbar slide in when the mouse comes near and leave with it. Right-click either one to choose when and how they appear, or to export and import your settings.
- **Same order as the folder**: pictures follow the sorting of the open Explorer window, else the name.
- **Videos** play right in the window: time line, volume, speed, frame by frame, full screen. Space plays and pauses, Left and Right jump 5 seconds (paused, they go to the previous or next file), Ctrl+S saves the current frame as a picture. Windows does the decoding, so MP4, MKV, MOV, WebM, AVI and WMV work out of the box. HEVC and AV1 need the matching video extension from the Microsoft Store; what Windows cannot decode opens in your default player.
- 13 filters and 8 sliders (E), undo and redo, photo info, GIF playback, full screen.
- Right-click for the menu, F1 for every shortcut.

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

This makes `target/release/leoview.exe`, a single file. `leoview.exe --register` adds it to "Open with" for the current user, `--unregister` removes it.

Settings are in `%APPDATA%\LeoView\settings.txt`.

## Licence

[MIT](LICENSE). The libraries inside the exe keep their own licences; they are listed in `THIRD-PARTY-LICENSES.txt` with each release.
