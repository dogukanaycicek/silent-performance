use std::path::Path;

fn main() {
    // Texts marked with @tr are translated from lang/<language>/LC_MESSAGES/silent-performance.po,
    // keyed by the English text alone (no per-component context).
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .with_bundled_translations("lang")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint UI failed to compile");
    println!("cargo:rerun-if-changed=lang");

    // Fan control needs administrator rights: embed a manifest so Windows asks for them on launch.
    // Only the app binary gets it, so `cargo test` still runs without a UAC prompt.
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:level='requireAdministrator'");

    // The icon Explorer, shortcuts and the installer show, and the name and version Windows shows
    // in Task Manager and the file's properties. The linker takes a compiled resource (.res) file
    // directly, so it is written here and no resource compiler is needed.
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let ico = std::fs::read("assets/icon.ico").expect("assets/icon.ico missing");
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("resources.res");
    std::fs::write(&out, resources(&ico, env!("CARGO_PKG_VERSION"))).expect("could not write resources.res");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const LANG_EN_US: u16 = 0x0409;

/// A .res file with the icon (every size in the .ico) and the version information.
fn resources(ico: &[u8], version: &str) -> Vec<u8> {
    let word = |at: usize| u16::from_le_bytes([ico[at], ico[at + 1]]);
    let dword = |at: usize| u32::from_le_bytes(ico[at..at + 4].try_into().unwrap()) as usize;
    assert!(ico.len() > 6 && word(2) == 1, "assets/icon.ico is not an icon file");

    let mut res = Vec::new();
    // A .res file starts with an empty entry.
    entry(&mut res, 0, 0, 0, 0, &[]);
    let count = word(4);
    // Icon group: the .ico header, with each image's file offset replaced by its resource id.
    let mut group = vec![0, 0, 1, 0];
    group.extend_from_slice(&count.to_le_bytes());
    for index in 0..count as usize {
        let header = 6 + 16 * index;
        let (size, offset) = (dword(header + 8), dword(header + 12));
        let id = index as u16 + 1;
        entry(&mut res, RT_ICON, id, 0x1010, LANG_EN_US, &ico[offset..offset + size]);
        group.extend_from_slice(&ico[header..header + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut res, RT_GROUP_ICON, 1, 0x1030, LANG_EN_US, &group);
    entry(&mut res, RT_VERSION, 1, 0x0030, LANG_EN_US, &version_info(version));
    res
}

/// One resource: header (type and name as numbers) and data, padded to 4 bytes.
fn entry(res: &mut Vec<u8>, kind: u16, id: u16, flags: u16, language: u16, data: &[u8]) {
    let mut header = Vec::with_capacity(32);
    header.extend_from_slice(&(data.len() as u32).to_le_bytes());
    header.extend_from_slice(&32u32.to_le_bytes());
    for value in [0xFFFF, kind, 0xFFFF, id] {
        header.extend_from_slice(&value.to_le_bytes());
    }
    header.extend_from_slice(&0u32.to_le_bytes()); // data version
    header.extend_from_slice(&flags.to_le_bytes());
    header.extend_from_slice(&language.to_le_bytes());
    header.extend_from_slice(&[0; 8]); // version, characteristics
    res.extend_from_slice(&header);
    res.extend_from_slice(data);
    pad(res);
}

fn pad(bytes: &mut Vec<u8>) {
    while !bytes.len().is_multiple_of(4) {
        bytes.push(0);
    }
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// One block of the version resource: length, value length, type (0 binary, 1 text), key, value
/// and child blocks, each aligned to 4 bytes.
fn block(key: &str, value: &[u8], value_length: u16, text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut bytes = vec![0, 0];
    bytes.extend_from_slice(&value_length.to_le_bytes());
    bytes.extend_from_slice(&(text as u16).to_le_bytes());
    bytes.extend_from_slice(&utf16(key));
    pad(&mut bytes);
    bytes.extend_from_slice(value);
    for child in children {
        pad(&mut bytes);
        bytes.extend_from_slice(child);
    }
    let length = bytes.len() as u16;
    bytes[..2].copy_from_slice(&length.to_le_bytes());
    bytes
}

fn version_info(version: &str) -> Vec<u8> {
    let mut parts = version.split(['.', '-']).map(|p| p.parse::<u32>().unwrap_or(0));
    let (major, minor, patch) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    let mut fixed = Vec::new();
    for value in [
        0xFEEF_04BD,               // signature
        0x0001_0000,               // structure version
        (major << 16) | minor,     // file version
        patch << 16,
        (major << 16) | minor,     // product version
        patch << 16,
        0x3F,                      // flags mask
        0,                         // flags
        0x0004_0004,               // Windows NT
        1,                         // application
        0,
        0,
        0,
    ] {
        fixed.extend_from_slice(&value.to_le_bytes());
    }
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", "Silent Performance"),
        ("FileDescription", "Silent Performance"),
        ("FileVersion", version),
        ("InternalName", "silent-performance"),
        ("LegalCopyright", "GPL-3.0-or-later"),
        ("OriginalFilename", "silent-performance.exe"),
        ("ProductName", "Silent Performance"),
        ("ProductVersion", version),
    ]
    .iter()
    .map(|(key, value)| block(key, &utf16(value), value.encode_utf16().count() as u16 + 1, true, &[]))
    .collect();
    let table = block("040904B0", &[], 0, true, &strings);
    let string_info = block("StringFileInfo", &[], 0, true, &[table]);
    let translation = [LANG_EN_US.to_le_bytes(), 1200u16.to_le_bytes()].concat();
    let var = block("Translation", &translation, 4, false, &[]);
    let var_info = block("VarFileInfo", &[], 0, true, &[var]);
    block("VS_VERSION_INFO", &fixed, fixed.len() as u16, false, &[string_info, var_info])
}
