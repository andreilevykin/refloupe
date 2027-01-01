use std::process::{Command, Stdio};

const IMAGE_ASSOC_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff", "tif", "ico", "avif", "heic", "heif",
    "svg", "psd", "cr2", "cr3", "nef", "arw", "dng", "raf", "orf", "rw2",
];

pub fn register_windows_file_associations() -> anyhow::Result<String> {
    if !cfg!(target_os = "windows") {
        anyhow::bail!("Привязка расширений Проводника доступна только на ОС Windows");
    }

    let exe_path = std::env::current_exe()?;
    let exe_str = exe_path.to_string_lossy().into_owned();
    let open_cmd = format!("\"{}\" \"%1\"", exe_str);
    let icon_val = format!("\"{}\",0", exe_str);

    reg_add_default(r"HKCU\Software\Classes\RefLoupe.Project", "Проект сцены RefLoupe")?;
    reg_add_default(r"HKCU\Software\Classes\RefLoupe.Project\DefaultIcon", &icon_val)?;
    reg_add_default(
        r"HKCU\Software\Classes\RefLoupe.Project\shell\open\command",
        &open_cmd,
    )?;
    reg_add_default(r"HKCU\Software\Classes\.rfb", "RefLoupe.Project")?;
    reg_add_empty_value(
        r"HKCU\Software\Classes\.rfb\OpenWithProgids",
        "RefLoupe.Project",
    )?;

    reg_add_default(r"HKCU\Software\Classes\RefLoupe.PureRef", "Сцена PureRef (RefLoupe)")?;
    reg_add_default(r"HKCU\Software\Classes\RefLoupe.PureRef\DefaultIcon", &icon_val)?;
    reg_add_default(
        r"HKCU\Software\Classes\RefLoupe.PureRef\shell\open\command",
        &open_cmd,
    )?;
    reg_add_empty_value(
        r"HKCU\Software\Classes\.pur\OpenWithProgids",
        "RefLoupe.PureRef",
    )?;

    reg_add_default(r"HKCU\Software\Classes\RefLoupe.Image", "Изображение RefLoupe")?;
    reg_add_default(r"HKCU\Software\Classes\RefLoupe.Image\DefaultIcon", &icon_val)?;
    reg_add_default(
        r"HKCU\Software\Classes\RefLoupe.Image\shell\open\command",
        &open_cmd,
    )?;
    reg_add_named_sz(
        r"HKCU\Software\Classes\Applications\refloupe.exe",
        "FriendlyAppName",
        "RefLoupe",
    )?;
    reg_add_default(
        r"HKCU\Software\Classes\Applications\refloupe.exe\shell\open\command",
        &open_cmd,
    )?;

    for ext in IMAGE_ASSOC_EXTENSIONS {
        let key = format!(r"HKCU\Software\Classes\.{}\OpenWithProgids", ext);
        let _ = reg_add_empty_value(&key, "RefLoupe.Image");
        let sup_key = r"HKCU\Software\Classes\Applications\refloupe.exe\SupportedTypes";
        let dot_ext = format!(".{}", ext);
        let _ = reg_add_empty_value(sup_key, &dot_ext);
    }

    Ok("Ассоциации для .rfb, .pur и изображений зарегистрированы в Windows".to_string())
}

pub fn unregister_windows_file_associations() -> anyhow::Result<String> {
    if !cfg!(target_os = "windows") {
        anyhow::bail!("Доступно только на ОС Windows");
    }

    for key in [
        r"HKCU\Software\Classes\RefLoupe.Project",
        r"HKCU\Software\Classes\RefLoupe.PureRef",
        r"HKCU\Software\Classes\RefLoupe.Image",
        r"HKCU\Software\Classes\Applications\refloupe.exe",
        r"HKCU\Software\Classes\.rfb",
    ] {
        let _ = run_reg(&["delete", key, "/f"]);
    }

    Ok("Файловые ассоциации RefLoupe удалены из профиля пользователя".to_string())
}

fn reg_add_default(key: &str, value: &str) -> anyhow::Result<()> {
    run_reg(&["add", key, "/ve", "/t", "REG_SZ", "/d", value, "/f"])
}

fn reg_add_named_sz(key: &str, value_name: &str, data: &str) -> anyhow::Result<()> {
    run_reg(&["add", key, "/v", value_name, "/t", "REG_SZ", "/d", data, "/f"])
}

fn reg_add_empty_value(key: &str, value_name: &str) -> anyhow::Result<()> {
    run_reg(&["add", key, "/v", value_name, "/t", "REG_NONE", "/f"])
}

fn run_reg(args: &[&str]) -> anyhow::Result<()> {
    let mut cmd = Command::new("reg");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console_window(&mut cmd);
    let out = cmd.output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("Ошибка записи реестра Windows: {}", err.trim());
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(target_os = "windows"))]
fn hide_console_window(_cmd: &mut Command) {}
