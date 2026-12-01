Prisma Desktop bundles FFmpeg and FFprobe as Tauri sidecars. The build manifest
records the source or binary archive and its SHA-256 for each target. The
installer ships a copy in this directory as `manifest.json`, alongside the
license and upstream notes in `FFmpeg-LICENSE.txt` and `FFmpeg-README.txt`.

- macOS builds use the FFmpeg 9.1 release and the pinned VideoLAN x264 stable
  commit. The build disables external library autodetection and uses the macOS
  SDK for TLS and system frameworks. The x264 license is in `x264-COPYING.txt`.
  [FFmpeg source](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz) ·
  [x264 source](https://code.videolan.org/videolan/x264/-/tree/b35605ace3ddf7c1a5d67a2eb553f034aef41d55)
- Windows and Linux use the static GPL builds from the FFmpeg 9.1 release
  branch. The FFmpeg-Builds recipe lists the external libraries and revisions.
  [Build recipe](https://github.com/FFmpeg-Builds/FFmpeg-Builds/tree/autobuild-2026-11-30-12-45) ·
  [FFmpeg source](https://github.com/FFmpeg/FFmpeg/tree/b19b76de5528db185d0887a931957afbb16d3194)

For local builds run `npm run prepare:media`. The script places executables in
`src-tauri/binaries`. Generated binaries, notices and manifest copies stay
outside version control.
