// Icon and version information of a program, for its build script (`#[path]`). The `.res` file is
// written here, so neither a crate nor the resource compiler of the Windows SDK is needed.

use std::path::Path;

const ICON: u16 = 3;
const GROUP_ICON: u16 = 14;
const VERSION: u16 = 16;

fn resource(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    let mut words = |values: &[u32]| values.iter().for_each(|v| out.extend(v.to_le_bytes()));
    // Type and name are numbers: 0xffff and the value. Then version, flags with language, twice 0.
    let number = |value: u16| 0xffff | u32::from(value) << 16;
    words(&[
        data.len() as u32,
        32,
        number(kind),
        number(id),
        0,
        0x0409_0000,
        0,
        0,
    ]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// A node of the version block: lengths, key, value, children, each on a multiple of 4.
fn node(key: &str, text: Option<&str>, value: &[u8], children: &[Vec<u8>]) -> Vec<u8> {
    let utf16 = |s: &str| {
        s.encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let value = text.map_or(value.to_vec(), utf16);
    // Text is counted in characters.
    let length = if text.is_some() {
        value.len() / 2
    } else {
        value.len()
    };
    let mut out = vec![0, 0];
    out.extend((length as u16).to_le_bytes());
    out.extend(u16::from(text.is_some()).to_le_bytes());
    out.extend(utf16(key));
    out.resize(out.len().next_multiple_of(4), 0);
    out.extend(value);
    for child in children {
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend(child);
    }
    let size = (out.len() as u16).to_le_bytes();
    out[..2].copy_from_slice(&size);
    out
}

/// `name` is what Task Manager shows.
pub fn embed(name: &str) {
    let icon_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../latch-shared/assets/latch.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    println!("cargo:rerun-if-changed=../latch-shared/build/resources.rs");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        return;
    }
    let icon = std::fs::read(&icon_path).expect("latch.ico");
    let mut out = Vec::new();
    // An empty entry marks the file as 32-bit resources.
    for word in [0u32, 32, 0xffff, 0xffff, 0, 0, 0, 0] {
        out.extend(word.to_le_bytes());
    }
    // The group is the header of the .ico with resource numbers in place of file offsets.
    let mut group = icon[..6].to_vec();
    for (at, entry) in icon[6..].chunks(16).take(usize::from(icon[4])).enumerate() {
        let number =
            |from: usize| u32::from_le_bytes(entry[from..from + 4].try_into().unwrap()) as usize;
        let id = at as u16 + 1;
        resource(
            &mut out,
            ICON,
            id,
            &icon[number(12)..number(12) + number(8)],
        );
        group.extend(&entry[..12]);
        group.extend(id.to_le_bytes());
    }
    resource(&mut out, GROUP_ICON, 1, &group);

    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut parts = version
        .split(['.', '-'])
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let mut part = || parts.next().unwrap_or(0);
    let (high, low) = (part() << 16 | part(), part() << 16);
    // VS_FIXEDFILEINFO: a program (1) for Windows NT (0x40004).
    let fixed: Vec<u8> = [
        0xfeef_04bd,
        0x1_0000,
        high,
        low,
        high,
        low,
        0x3f,
        0,
        0x4_0004,
        1,
        0,
        0,
        0,
    ]
    .iter()
    .flat_map(|value: &u32| value.to_le_bytes())
    .collect();
    let strings = [
        ("FileDescription", name),
        ("FileVersion", &version),
        ("ProductName", "Latch"),
        ("ProductVersion", &version),
    ]
    .map(|(key, text)| node(key, Some(text), &[], &[]));
    let table = node("040904b0", None, &[], &strings);
    let language = node("Translation", None, &[0x09, 0x04, 0xb0, 0x04], &[]);
    let info = node(
        "VS_VERSION_INFO",
        None,
        &fixed,
        &[
            node("StringFileInfo", None, &[], &[table]),
            node("VarFileInfo", None, &[], &[language]),
        ],
    );
    resource(&mut out, VERSION, 1, &info);

    let file = Path::new(&std::env::var("OUT_DIR").unwrap()).join("latch.res");
    std::fs::write(&file, out).expect("latch.res");
    println!("cargo:rustc-link-arg-bins={}", file.display());
}
