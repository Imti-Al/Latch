# Third-party notices

Latch is licensed under the GNU General Public License, version 3 ([LICENSE](LICENSE)). It uses or includes the work below.
The installer ships the full licence texts of FFmpeg, the adapted code and every crate (`tools/installer/notices.ps1`
collects them into `THIRD-PARTY-NOTICES.txt`).

| Work | Licence | Use |
|---|---|---|
| [FFmpeg](https://ffmpeg.org) 7.1.1, build by [gyan.dev](https://www.gyan.dev/ffmpeg/builds/) | GPL-3.0 | Shared libraries shipped with Latch |
| [Slint](https://slint.dev) | GPL-3.0-only | User interface |
| [OBS Studio](https://github.com/obsproject/obs-studio) | GPL-2.0-or-later | First entries of the list of programs that are never hooked (`crates/latch-shared/src/policy.rs`); design reference for game capture |
| [hudhook](https://github.com/veeenu/hudhook) | MIT | Parts of `crates/latch-hook/src/d3d12_hook.rs`; the notice is in the file |
| [MinHook](https://github.com/TsudaKageyu/minhook) | BSD-2-Clause | Function hooks, through its Rust crate |
| Rust crates | see `Cargo.lock` and the installed notices | Libraries |
