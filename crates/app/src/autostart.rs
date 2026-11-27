#[cfg(windows)]
pub fn enable() -> std::io::Result<()> {
    use winreg::enums::*;
    use winreg::RegKey;

    let exe = std::env::current_exe()?;
    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let run = hkcu
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
        .or_else(|_| hkcu.create_subkey(RUN_KEY).map(|(key, _)| key))?;

    run.set_value("Droven", &format!("\"{}\" --startup", exe.display()))
}

#[cfg(not(windows))]
pub fn enable() -> std::io::Result<()> {
    Ok(())
}
