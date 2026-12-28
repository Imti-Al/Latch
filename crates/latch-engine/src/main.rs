#[cfg(windows)]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("--probe") => {
            println!(
                "{}",
                serde_json::to_string_pretty(&latch_engine::capabilities::probe())?
            );
            Ok(())
        }
        Some("--encode-spike") => {
            let output = std::env::args()
                .nth(2)
                .unwrap_or_else(|| "artifacts/nvenc-spike.h264".into());
            let result = latch_engine::spike::encode_h264(std::path::Path::new(&output))?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        Some("--session-test") => {
            // Scripted end-to-end: arm → replay-only save → pre-roll recording → clean
            // recording → second replay save → disarm. Usage: --session-test <pid|fg> [auto|hook|wgc]
            let pid = std::env::args().nth(2).and_then(|pid| pid.parse().ok());
            let backend =
                latch_engine::session::Backend::parse(std::env::args().nth(3).as_deref())?;
            println!("{}", latch_engine::session_test::run(pid, backend)?);
            Ok(())
        }
        Some("--audio-spike") => {
            let microphone = std::env::args().nth(2).as_deref() == Some("microphone");
            let output = std::env::args().nth(3).unwrap_or_else(|| {
                if microphone {
                    "artifacts/microphone.wav".into()
                } else {
                    "artifacts/system.wav".into()
                }
            });
            let result =
                latch_engine::audio::capture_wav(std::path::Path::new(&output), microphone)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        Some("--aac-spike") => {
            let microphone = std::env::args().nth(2).as_deref() == Some("microphone");
            let output = std::env::args().nth(3).unwrap_or_else(|| {
                if microphone {
                    "artifacts/microphone-aac.mkv".into()
                } else {
                    "artifacts/system-aac.mkv".into()
                }
            });
            let result =
                latch_engine::audio::capture_aac(std::path::Path::new(&output), microphone)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
            Ok(())
        }
        Some("--hook-spike") => {
            let output = std::env::args()
                .nth(2)
                .unwrap_or_else(|| "artifacts/hook-spike.mkv".into());
            let flags: Vec<String> = std::env::args().skip(3).collect();
            println!(
                "{}",
                latch_engine::hook_spike::run(std::path::Path::new(&output), &flags)?
            );
            Ok(())
        }
        Some("--hook-attach") => {
            let pid: u32 = std::env::args()
                .nth(2)
                .and_then(|pid| pid.parse().ok())
                .ok_or("usage: --hook-attach <pid> [seconds] [output]")?;
            let seconds = std::env::args()
                .nth(3)
                .and_then(|value| value.parse().ok())
                .unwrap_or(10);
            let output = std::env::args()
                .nth(4)
                .unwrap_or_else(|| "artifacts/hook-attach.mkv".into());
            println!(
                "{}",
                latch_engine::hook_spike::attach(std::path::Path::new(&output), pid, seconds)?
            );
            Ok(())
        }
        Some("--audio-devices") => {
            for (direction, name, default) in latch_engine::audio::list_endpoints()? {
                println!("{direction:6} {}{name}", if default { "* " } else { "  " });
            }
            println!(
                "(* = Windows default; use any name, or part of it, in config.json audio.system_device / microphone_device)"
            );
            Ok(())
        }
        Some("--audio-tone") => {
            let device = std::env::args()
                .nth(2)
                .ok_or("usage: --audio-tone <output device> [seconds]")?;
            let seconds = std::env::args()
                .nth(3)
                .and_then(|value| value.parse().ok())
                .unwrap_or(8);
            println!(
                "played to: {}",
                latch_engine::audio::play_tone(&device, seconds)?
            );
            Ok(())
        }
        Some("--audio-level") => {
            // --audio-level system|microphone [device-name] [seconds]
            let microphone = std::env::args().nth(2).as_deref() == Some("microphone");
            let device = std::env::args().nth(3).filter(|name| name != "default");
            let seconds = std::env::args()
                .nth(4)
                .and_then(|value| value.parse().ok())
                .unwrap_or(5);
            let (name, peak) =
                latch_engine::audio::measure_level(microphone, device.as_deref(), seconds)?;
            let db = if peak > 0.0 {
                20.0 * peak.log10()
            } else {
                f32::NEG_INFINITY
            };
            println!("{name}: peak {peak:.4} ({db:.1} dBFS) over {seconds} s");
            Ok(())
        }
        Some("--serve") => latch_engine::control::serve().map_err(Into::into),
        Some("--background") => {
            // The same engine without a console; its messages go to engine.log.
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let directory = latch_engine::settings::data_directory();
            std::fs::create_dir_all(&directory)?;
            let log = std::fs::File::create(directory.join("engine.log"))?;
            std::process::Command::new(std::env::current_exe()?)
                .arg("--serve")
                .stdin(std::process::Stdio::null())
                .stdout(log.try_clone()?)
                .stderr(log)
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()?;
            Ok(())
        }
        Some("--target") => {
            use latch_shared::{CaptureTarget, ControlCommand, ControlRequest};
            let args: Vec<String> = std::env::args().skip(2).collect();
            let target = match args.first().map(String::as_str) {
                None => {
                    let status = latch_engine::control::request(&ControlRequest::new(
                        1,
                        ControlCommand::QueryStatus,
                    ))?
                    .status
                    .unwrap_or_default();
                    println!("{}", serde_json::to_string(&status.capture_target)?);
                    return Ok(());
                }
                Some("any") => CaptureTarget::AnyGame,
                Some("foreground") => CaptureTarget::Foreground,
                Some("window") => CaptureTarget::Window {
                    exe: args
                        .get(1)
                        .cloned()
                        .ok_or("window needs an executable name")?,
                },
                Some("display") => CaptureTarget::Display {
                    index: args
                        .get(1)
                        .and_then(|n| n.parse().ok())
                        .ok_or("display needs a number (0 = first)")?,
                },
                Some(other) => {
                    return Err(format!(
                        "unknown target {other:?} (any|foreground|window <exe>|display <n>)"
                    )
                    .into());
                }
            };
            let response = latch_engine::control::request(&ControlRequest::new(
                1,
                ControlCommand::SetCaptureTarget { target },
            ))?;
            println!(
                "{}",
                response
                    .error
                    .unwrap_or_else(|| "capture target set".into())
            );
            Ok(())
        }
        Some("--sources") => {
            use latch_shared::{ControlCommand, ControlRequest};
            let response = latch_engine::control::request(&ControlRequest::new(
                1,
                ControlCommand::ListCaptureSources,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response.sources)?);
            Ok(())
        }
        Some("--autostart") => {
            let enabled = match std::env::args().nth(2).as_deref() {
                Some("on") => true,
                Some("off") => false,
                _ => {
                    println!(
                        "start with Windows: {}",
                        latch_engine::settings::autostart_enabled()
                    );
                    return Ok(());
                }
            };
            latch_engine::settings::set_autostart(enabled)?;
            println!("start with Windows: {enabled}");
            Ok(())
        }
        Some("--status") => {
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                1,
                latch_shared::ControlCommand::QueryStatus,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--arm") => {
            let pid = std::env::args().nth(2).and_then(|pid| pid.parse().ok());
            let backend = std::env::args().nth(3);
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                7,
                latch_shared::ControlCommand::StartCapture { pid, backend },
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--disarm") => {
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                8,
                latch_shared::ControlCommand::StopCapture,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--screenshot") => {
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                12,
                latch_shared::ControlCommand::TakeScreenshot,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--start") => {
            let include_replay = std::env::args().nth(2).as_deref() != Some("clean");
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                3,
                latch_shared::ControlCommand::StartRecording { include_replay },
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--save") => {
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                5,
                latch_shared::ControlCommand::SaveReplay,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--replay") => {
            let enabled = match std::env::args().nth(2).as_deref() {
                Some("on") => true,
                Some("off") => false,
                _ => return Err("usage: --replay on|off".into()),
            };
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                6,
                latch_shared::ControlCommand::SetReplayEnabled { enabled },
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--switch") => {
            let second = match std::env::args().nth(2).as_deref() {
                Some("second") => true,
                Some("game") => false,
                _ => return Err("usage: --switch second|game".into()),
            };
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                13,
                latch_shared::ControlCommand::SwitchSource { second },
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--stop") => {
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                4,
                latch_shared::ControlCommand::StopRecording,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--shutdown") => {
            let response = latch_engine::control::request(&latch_shared::ControlRequest::new(
                2,
                latch_shared::ControlCommand::Shutdown,
            ))?;
            println!("{}", serde_json::to_string_pretty(&response)?);
            Ok(())
        }
        Some("--help") | None => {
            println!(
                "Latch engine\n\n--probe          Report NVIDIA, D3D11, NVENC and WGC capabilities\n--encode-spike   Write a 120-frame H.264 NVENC spike\n--hook-spike     Inject into a launched dx11_target and record it [out] [--resize --msaa --srgb]\n--hook-attach    Inject into a running process: <pid> [seconds] [out]\n--session-test   Scripted replay/recording run: <pid|fg> [auto|hook|wgc]\n--audio-spike    Capture 50 system or microphone audio buffers\n--aac-spike      Encode 50 audio buffers as AAC in MKV\n--serve          Listen on the local control pipe\n--audio-devices  List audio endpoints (and the Windows defaults)\n--audio-level    Peak level of an endpoint: system|microphone [name|default] [seconds]\n--background     Start the engine hidden (log: %APPDATA%\\Latch\\engine.log)\n--arm            Arm capture + RAM replay: [pid] [auto|hook|wgc] (default: foreground)\n--disarm         Stop capture\n--start          Start continuous recording (use 'clean' to omit pre-roll)\n--save           Save the current replay buffer\n--screenshot     Save a PNG of the capture, or of the window in front\n--replay         Enable or disable replay admission (on|off)\n--stop           Stop continuous recording\n--switch         Show the second source or the game in the capture: second|game\n--target         What arming captures: any|foreground|window <exe>|display <n> (no argument shows it)\n--sources        List monitors and windows a target can name\n--autostart      Start with Windows: on|off (no argument shows it)\n--status         Query engine status\n\nHotkeys: (defaults) Alt+F10 save replay, Alt+F9 start/stop recording, Alt+Shift+F10 arm capture on the foreground game / toggle replay\nSettings: %APPDATA%\\Latch\\config.json"
            );
            Ok(())
        }
        Some(argument) => Err(format!("unknown argument: {argument}").into()),
    }
}

#[cfg(not(windows))]
fn run() -> Result<(), Box<dyn std::error::Error>> {
    Err("Latch currently supports Windows only".into())
}

fn main() {
    // Real pixel coordinates everywhere (tray icon rectangle, monitors, overlay placement).
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
            windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        );
    }
    if let Err(error) = run() {
        eprintln!("latch-engine: {error}");
        std::process::exit(1);
    }
}
