use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/refloupe.ico");
    println!("cargo:rerun-if-changed=build.rs");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ico_path = manifest_dir.join("assets").join("refloupe.ico");
    if !ico_path.is_file() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("refloupe_icon.res");

    let compiled_via_rc = try_compile_with_rc_exe(&ico_path, &out_dir, &res_path);
    if !compiled_via_rc {
        if let Ok(ico_bytes) = fs::read(&ico_path) {
            let _ = write_win32_icon_res_directly(&ico_bytes, &res_path);
        }
    }

    if res_path.is_file() && target_env == "msvc" {
        println!("cargo:rustc-link-arg-bins={}", res_path.display());
    }
}

fn try_compile_with_rc_exe(ico_path: &Path, out_dir: &Path, res_path: &Path) -> bool {
    let Some(rc_exe) = find_windows_rc_exe() else {
        return false;
    };

    let rc_script = out_dir.join("refloupe_icon.rc");
    let escaped_ico = ico_path.to_string_lossy().replace('\\', "\\\\");
    if fs::write(&rc_script, format!("1 ICON \"{}\"\r\n", escaped_ico)).is_err() {
        return false;
    }

    Command::new(rc_exe)
        .args([
            "/nologo",
            "/fo",
            &res_path.to_string_lossy(),
            &rc_script.to_string_lossy(),
        ])
        .status()
        .map(|s| s.success() && res_path.is_file())
        .unwrap_or(false)
}

fn find_windows_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }

    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_root).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path().join("x64").join("rc.exe"))
        .filter(|p| p.is_file())
        .collect();
    candidates.sort();
    candidates.pop()
}

fn write_win32_icon_res_directly(ico: &[u8], out_res: &Path) -> std::io::Result<()> {
    if ico.len() < 22 || u16::from_le_bytes([ico[0], ico[1]]) != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Invalid ICO header",
        ));
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if count == 0 || ico.len() < 6 + count * 16 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Truncated ICO directory",
        ));
    }

    let mut res = Vec::with_capacity(ico.len() + 256);

    // Exact 32-byte Win32 32-bit .res magic dummy record required by MSVC cvtres.exe (LanguageId = 0x0000)
    write_res_record_header(&mut res, 0, 0, 0, 0x0000, 0x0000);

    let mut grp_dir = Vec::with_capacity(6 + count * 14);
    grp_dir.extend_from_slice(&0u16.to_le_bytes());
    grp_dir.extend_from_slice(&1u16.to_le_bytes());
    grp_dir.extend_from_slice(&(count as u16).to_le_bytes());

    for idx in 0..count {
        let base = 6 + idx * 16;
        let entry = &ico[base..base + 16];
        let bytes_in_res =
            u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_offset =
            u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        if img_offset.saturating_add(bytes_in_res) > ico.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "ICO frame out of bounds",
            ));
        }

        let icon_id = (idx + 1) as u16;
        let payload = &ico[img_offset..img_offset + bytes_in_res];

        // RT_ICON (type = 3)
        write_res_record_header(&mut res, payload.len() as u32, 3, icon_id, 0x1010, 0x0409);
        res.extend_from_slice(payload);
        pad_to_dword(&mut res);

        grp_dir.extend_from_slice(&entry[..12]);
        grp_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON (type = 14, ID = 1)
    write_res_record_header(&mut res, grp_dir.len() as u32, 14, 1, 0x1030, 0x0409);
    res.extend_from_slice(&grp_dir);
    pad_to_dword(&mut res);

    fs::write(out_res, res)
}

fn write_res_record_header(
    out: &mut Vec<u8>,
    data_size: u32,
    res_type: u16,
    name_id: u16,
    mem_flags: u16,
    lang_id: u16,
) {
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&mem_flags.to_le_bytes());
    out.extend_from_slice(&lang_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
}

fn pad_to_dword(out: &mut Vec<u8>) {
    while out.len() % 4 != 0 {
        out.push(0);
    }
}
