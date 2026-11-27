# Droven

Fast and lightweight Windows download manager (Rust + Slint) with multi-segment downloads and local Chrome/Edge and Firefox extensions.

## Prerequisites (all free)
1. Rust: https://rustup.rs (toolchain `stable-x86_64-pc-windows-msvc`)
2. Visual Studio Build Tools -> workload "Desktop development with C++"

## Run
```
cargo run -p droven
```
Release build (single small .exe):
```
cargo build --release -p droven
```
Output: `target/release/droven.exe`

## Install the Firefox extension
Click **Firefox Extension** in the app: the Mozilla-signed `droven-firefox.xpi` file is prepared and highlighted in Explorer.

1. Open Firefox.
2. Drag the `.xpi` file into a Firefox window and drop it.
3. Click **Add** when Firefox asks for permission.

The add-on is already signed by Mozilla, so it stays installed after you restart Firefox. No `about:config` changes or AMO submission are needed. Once installed, the extension connects to Droven automatically. Run Droven before downloading.

Note: the signed `.xpi` keeps its original internal add-on name because changing it would break Mozilla's signature. A future re-sign would be needed to change that display name.

## Install the Chrome / Edge / Brave extension
1. Run the app and click **Chrome Extension** (a folder is created and opened in Explorer).
2. Chrome/Edge: `chrome://extensions` -> Developer mode -> Load unpacked -> select that folder.
3. Any download in the browser is forwarded to Droven while the app is running.

## Structure
- `crates/core`  : download engine (no GUI)
- `crates/app`   : Slint GUI, local server 127.0.0.1:38621, extension packaging
- `extension/`   : extension sources (embedded into the .exe at build time)

## Download folder
On first run, Droven asks you to pick a main folder. Files are automatically sorted into
sub-folders: `Music`, `Videos`, `Documents`, `Compressed`, `Programs`, `Images`, `Other`.
The folder can be changed with **Change Folder** (only affects new downloads).

## Features
- Tabs **All / Unfinished / Queue / Completed**, newest downloads first.
- **+** button to paste a link. **Open** / **Folder** buttons for completed files.
- **Details** per file: location, URL, size, and a per-file speed limit (KB/s).
- **Remove** / **Clear completed** only clean the list; files on disk are not deleted.
- File and category names come from the server response (Content-Disposition / Content-Type).

## History and queue
- History is stored in SQLite (`%LOCALAPPDATA%\Droven\Droven\data\droven.db`). Downloads that were
  paused (or running when the app closed) can be resumed after reopening Droven.
- **Queue**: the + dialog has an "Add to Queue" button. Queued files download one by one
  (up to N at a time) after pressing "Start Queue".
