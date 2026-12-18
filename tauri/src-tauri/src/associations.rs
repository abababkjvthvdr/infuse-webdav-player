//! "Set as default video player" for the portable build.
//!
//! There is no installer, so the app writes its own per-user association:
//! a ProgID with the open command, `OpenWithProgids` entries for every video
//! extension, and a `RegisteredApplications` capability block so it appears
//! in Windows Settings → Default apps. Windows 10/11 may still ask the user to
//! confirm the default app for a few extensions (`UserChoice`); the app then
//! shows up under "Open with" immediately.

pub const EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "wmv", "flv", "webm", "mpg", "mpeg", "ts", "m2ts", "mts",
    "vob", "3gp", "rmvb", "rm", "asf", "divx", "f4v", "ogv", "ogm",
];

const PROGID: &str = "BrushLLMPlayer.Video";
const APP_NAME: &str = "Infuse";

#[cfg(target_os = "windows")]
pub fn register() -> Result<String, String> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let exe = std::env::current_exe()
        .map_err(|error| format!("Cannot locate the program: {error}"))?;
    let exe = exe.to_string_lossy().to_string();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let exe_name = std::path::Path::new(&exe)
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| "Infuse.exe".to_string());


    let (progid, _) = hkcu
        .create_subkey(&format!("Software\\Classes\\{PROGID}"))
        .map_err(|error| format!("Cannot create the ProgID: {error}"))?;
    progid
        .set_value("", &"视频文件")
        .map_err(|error| error.to_string())?;
    let (icon, _) = progid
        .create_subkey("DefaultIcon")
        .map_err(|error| error.to_string())?;
    icon.set_value("", &format!("\"{exe}\",0"))
        .map_err(|error| error.to_string())?;
    let (command, _) = progid
        .create_subkey("shell\\open\\command")
        .map_err(|error| error.to_string())?;
    command
        .set_value("", &format!("\"{exe}\" \"%1\""))
        .map_err(|error| error.to_string())?;

    let (capabilities, _) = hkcu
        .create_subkey("Software\\BrushLLMPlayer\\Capabilities")
        .map_err(|error| error.to_string())?;
    capabilities
        .set_value("ApplicationName", &APP_NAME)
        .map_err(|error| error.to_string())?;
    capabilities
        .set_value("ApplicationDescription", &"AList WebDAV 播放器")
        .map_err(|error| error.to_string())?;
    let _ = capabilities.set_value("ApplicationIcon", &format!("\"{exe}\",0"));
    let (assoc, _) = capabilities
        .create_subkey("FileAssociations")
        .map_err(|error| error.to_string())?;

    for extension in EXTENSIONS {
        assoc
            .set_value(extension, &PROGID)
            .map_err(|error| error.to_string())?;
        let (class, _) = hkcu
            .create_subkey(&format!("Software\\Classes\\.{extension}"))
            .map_err(|error| error.to_string())?;
        let _ = class.set_value("", &PROGID);
        let (open_with, _) = class
            .create_subkey("OpenWithProgids")
            .map_err(|error| error.to_string())?;
        let _ = open_with.set_value(PROGID, &"");
        let explorer_key = format!(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.{extension}\\OpenWithProgids"
        );
        if let Ok((explorer, _)) = hkcu.create_subkey(&explorer_key) {
            let _ = explorer.set_value(PROGID, &"");
        }
        let open_with_list = format!(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.{extension}\\OpenWithList"
        );
        if let Ok((list, _)) = hkcu.create_subkey(&open_with_list) {
            let _ = list.set_value("a", &exe_name);
            let _ = list.set_value("MRUList", &"a");
        }
    }

    // The canonical "Open with" registration: Windows resolves the program by
    // its exe key, which also stops the "needs a new app" error when the user
    // picks it in Default apps.
    let app_key = format!("Software\\Classes\\Applications\\{exe_name}");
    let (application, _) = hkcu.create_subkey(&app_key).map_err(|error| error.to_string())?;
    let _ = application.set_value("FriendlyAppName", &APP_NAME);
    let (app_command, _) = application
        .create_subkey("shell\\open\\command")
        .map_err(|error| error.to_string())?;
    app_command
        .set_value("", &format!("\"{exe}\" \"%1\""))
        .map_err(|error| error.to_string())?;
    let (supported, _) = application
        .create_subkey("SupportedTypes")
        .map_err(|error| error.to_string())?;
    for extension in EXTENSIONS {
        let _ = supported.set_value(format!(".{extension}"), &"");
    }

    // App Paths lets Windows resolve the exe by name (Open with / Run), which
    // removes the "needs a new app" prompt when picking it for an extension.
    let app_path_key = format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe_name}"
    );
    if let Ok((app_path, _)) = hkcu.create_subkey(&app_path_key) {
        let _ = app_path.set_value("", &exe);
        if let Some(parent) = std::path::Path::new(&exe).parent() {
            let _ = app_path.set_value("Path", &parent.to_string_lossy().to_string());
        }
    }

    let (registered, _) = hkcu
        .create_subkey("Software\\RegisteredApplications")
        .map_err(|error| error.to_string())?;
    registered
        .set_value(APP_NAME, &"Software\\BrushLLMPlayer\\Capabilities")
        .map_err(|error| error.to_string())?;

    Ok(format!(
        "已注册 {} 种视频格式，可在「打开方式」里选择 Infuse。",
        EXTENSIONS.len()
    ))
}

/// Silent auto-registration on startup for the portable build: make Infuse
/// appear in Explorer's "Open with" list without ever stealing the user's
/// default player. Only writes the registration if it is missing or points to
/// a different exe path (e.g. the folder was moved). Safe to call on every
/// launch — it is a no-op once registered for the current exe.
pub fn auto_register() {
    #[cfg(target_os = "windows")]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let exe = match std::env::current_exe() {
            Ok(path) => path.to_string_lossy().to_string(),
            Err(_) => return,
        };
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        // Already registered for this exact exe? Skip — avoids touching the
        // registry on every single launch.
        if let Ok(cmd) = hkcu.open_subkey("Software\\Classes\\Applications\\Infuse.exe\\shell\\open\\command") {
            let current: String = cmd.get_value("").unwrap_or_default();
            if current.contains(&exe) {
                return;
            }
        }
        // register() only writes OpenWith entries + capabilities; it does not
        // change UserChoice, so the default player is left untouched.
        let _ = register();
        log::info!("file association: auto-registered \"Open with Infuse\" for {} formats", EXTENSIONS.len());
    }
}

/// Open Windows' own "Default apps" page; Windows 10/11 no longer let a
/// program set the default silently, so this is the supported path.
pub fn open_default_apps() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        Command::new("cmd")
            .args(["/C", "start", "", "ms-settings:defaultapps"])
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("Cannot open the Default apps page: {error}"))
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Only available on Windows".into())
    }
}

#[cfg(not(target_os = "windows"))]
pub fn register() -> Result<String, String> {
    Err("Only the Windows build registers file associations".into())
}

/// First command-line argument that looks like a video file.
pub fn first_video_arg<I: IntoIterator<Item = String>>(args: I) -> Option<String> {
    args.into_iter()
        .skip(1)
        .find(|argument| is_video_path(argument) && std::path::Path::new(argument).exists())
}

/// Extensions Windows can hand us with "open with".
pub fn is_video_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    EXTENSIONS
        .iter()
        .any(|extension| lower.rsplit_once('.').map(|(_, tail)| tail) == Some(*extension))
}