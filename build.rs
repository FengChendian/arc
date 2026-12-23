use std::{env, fs, path::PathBuf};

// Windows MSVC: drop a single- or multi-size icon at assets/icon.ico.
fn main() {
    if env::var("TARGET").is_ok_and(|target| target.ends_with("windows-msvc")) {
        const ICON: &str = "assets/icon.ico";
        let ico = match fs::read(ICON) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                println!("cargo:rerun-if-changed=assets");
                return;
            }
            Err(err) => panic!("Cannot read {ICON}: {err}"),
        };
        println!("cargo:rerun-if-changed={ICON}");
        let res = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("icon.res");
        fs::write(&res, icon_resources(&ico)).expect("Cannot write icon.res");
        println!("cargo:rustc-link-arg-bins={}", res.display());
    }
}

fn icon_resources(ico: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    assert!(
        ico.len() >= 6 && ico[..4] == [0, 0, 1, 0],
        "Invalid ICO header"
    );
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let end = 6 + usize::from(count) * 16;
    assert!(count > 0 && end <= ico.len(), "Invalid ICO directory");

    let mut res = Vec::new();
    resource(&mut res, 0, 0, &[]); // Required null record.
    let mut group = ico[..6].to_vec();
    let (entries, _) = ico[6..end].as_chunks::<16>();
    for (id, entry) in (1..=count).zip(entries) {
        let size = u32::from_le_bytes(entry[8..12].try_into().unwrap()) as usize;
        let offset = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize;
        assert!(
            offset >= end && offset <= ico.len() && size > 0 && size <= ico.len() - offset,
            "Invalid ICO image {id}"
        );
        resource(&mut res, RT_ICON, id, &ico[offset..offset + size]);
        // The Win32 group stores a 16-bit resource ID instead of a file offset.
        group.extend_from_slice(&entry[..12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    resource(&mut res, RT_GROUP_ICON, 1, &group); // GPUI loads icon group 1.
    res
}

// Numeric type and name make the Win32 RESOURCEHEADER exactly 32 bytes.
fn resource(out: &mut Vec<u8>, kind: u16, id: u16, bytes: &[u8]) {
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    for word in [0xffff, kind, 0xffff, id] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&[0; 16]); // Neutral language, default flags and version.
    out.extend_from_slice(bytes);
    out.resize(out.len().next_multiple_of(4), 0);
}
