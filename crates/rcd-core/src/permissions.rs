//! What the operating system has to allow for the app to work, asked for at startup.
//!
//! - macOS: the Local Network permission (LAN discovery, direct LAN sessions) and access to
//!   Desktop, Documents and Downloads, which Claude works in on the host. macOS only shows its
//!   prompts when the app first uses these, so `request_at_startup` uses each once. An app run
//!   straight from Downloads is "translocated" (a read-only copy at a random path), which
//!   breaks the permissions and the updater.
//!   Screen control also needs Accessibility (read windows, mouse and keyboard) and Screen
//!   Recording; those are only checked here, and asked for from the card's button, since
//!   most hosts never allow screen control.
//! - Windows: an inbound firewall rule, so LAN discovery and direct connections reach the app.
//!   Windows asks on its own the first time the app listens; if that was dismissed, the rule
//!   can be added with an administrator (UAC) prompt.

/// Something the user has to allow, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub title: String,
    pub detail: String,
    pub action: Option<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Opens a page of the system settings.
    OpenSettings(&'static str),
    /// Adds the Windows firewall rule (asks for administrator rights).
    AllowFirewall,
    /// macOS: shows the Accessibility and Screen Recording prompts, which also list the app in
    /// those settings pages.
    AllowScreenControl,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::OpenSettings(_) => "Abrir Ajustes",
            Action::AllowFirewall => "Permitir no firewall",
            Action::AllowScreenControl => "Permitir",
        }
    }
}

#[cfg(target_os = "macos")]
const LOCAL_NETWORK_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_LocalNetwork";
#[cfg(target_os = "macos")]
const FILES_SETTINGS: &str = "x-apple.systempreferences:com.apple.preference.security?Privacy_FilesAndFolders";

/// Uses each protected resource once, so the system asks now rather than in the middle of a
/// session, and returns what is still missing. Blocking (prompts wait for the user): call it
/// off the UI thread.
pub fn request_at_startup() -> Vec<Issue> {
    #[cfg(target_os = "macos")]
    {
        macos::request()
    }
    #[cfg(windows)]
    {
        windows::check()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

/// Carries out an issue's action.
pub fn run(action: Action) -> std::io::Result<()> {
    match action {
        Action::OpenSettings(url) => open_url(url),
        Action::AllowScreenControl => {
            #[cfg(target_os = "macos")]
            {
                macos::request_screen_control()
            }
            #[cfg(not(target_os = "macos"))]
            {
                Ok(())
            }
        }
        Action::AllowFirewall => {
            #[cfg(windows)]
            {
                windows::allow_firewall()
            }
            #[cfg(not(windows))]
            {
                Ok(())
            }
        }
    }
}

/// Whether the app may read other apps' windows and send mouse and keyboard input. Only
/// macOS asks; elsewhere this is always allowed.
pub fn accessibility_allowed() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::accessibility_allowed()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

fn open_url(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(windows)]
    let mut command = {
        let mut c = std::process::Command::new("explorer");
        std::os::windows::process::CommandExt::creation_flags(&mut c, 0x0800_0000); // CREATE_NO_WINDOW
        c
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = std::process::Command::new("xdg-open");
    command.arg(url).spawn().map(|_| ())
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    pub fn request() -> Vec<Issue> {
        let mut issues = Vec::new();
        if let Some(issue) = translocated() {
            issues.push(issue);
        }
        if local_network_denied() {
            issues.push(Issue {
                title: "Rede local bloqueada pelo macOS".into(),
                detail: "Sem ela, computadores na mesma rede não se encontram. Ative o RemoteClaudeDesk em \
                         Privacidade e Segurança → Rede Local."
                    .into(),
                action: Some(Action::OpenSettings(LOCAL_NETWORK_SETTINGS)),
            });
        }
        let denied: Vec<&str> = folders()
            .into_iter()
            .filter(|(_, path)| {
                // Reading the folder is what makes macOS ask; denied stays an error afterwards.
                std::fs::read_dir(path).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
            })
            .map(|(name, _)| name)
            .collect();
        if !denied.is_empty() {
            issues.push(Issue {
                title: format!("Sem acesso a: {}", denied.join(", ")),
                detail: "O Claude não vai conseguir ler nem editar arquivos nessas pastas quando alguém acessar \
                         este computador. Ative o RemoteClaudeDesk em Privacidade e Segurança → Arquivos e Pastas."
                    .into(),
                action: Some(Action::OpenSettings(FILES_SETTINGS)),
            });
        }
        let missing: Vec<&str> = [
            (!accessibility_allowed()).then_some("Acessibilidade"),
            (!unsafe { CGPreflightScreenCaptureAccess() }).then_some("Gravação de Tela"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !missing.is_empty() {
            issues.push(Issue {
                title: format!("Controle da tela (opcional): falta {}", missing.join(" e ")),
                detail: "Só é preciso se você for deixar o Claude ver a tela e usar o mouse e o teclado deste Mac. \
                         Se já aparece ativado em Privacidade e Segurança, é de uma versão anterior do app: clique em \
                         Permitir, ative de novo e reabra o app."
                    .into(),
                action: Some(Action::AllowScreenControl),
            });
        }
        issues
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef) -> bool;
        static kAXTrustedCheckOptionPrompt: core_foundation::string::CFStringRef;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    pub fn accessibility_allowed() -> bool {
        unsafe { AXIsProcessTrusted() }
    }

    /// `CFBundleIdentifier` in packaging/macos/Info.plist.
    const BUNDLE_ID: &str = "dev.remoteclaudedesk.app";

    /// macOS shows each prompt (and lists the app in Settings) only when asked this way.
    ///
    /// A permission given to a build with another signature (every ad-hoc build is one) still
    /// shows as on in Settings but no longer applies, and macOS neither asks again nor lets the
    /// app in. So a missing permission is first reset: the stale entry goes away and the
    /// prompt lists this build.
    pub fn request_screen_control() -> std::io::Result<()> {
        use core_foundation::base::TCFType as _;
        use core_foundation::boolean::CFBoolean;
        use core_foundation::dictionary::CFDictionary;
        use core_foundation::string::CFString;

        if !accessibility_allowed() {
            reset("Accessibility");
            let key = unsafe { CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt) };
            let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
            unsafe { AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef()) };
        }
        if !unsafe { CGPreflightScreenCaptureAccess() } {
            reset("ScreenCapture");
            unsafe { CGRequestScreenCaptureAccess() };
        }
        Ok(())
    }

    /// Forgets this app's answer for one privacy `service`. Best effort: without an entry,
    /// or if `tccutil` fails, the prompt below still runs.
    fn reset(service: &str) {
        let _ = std::process::Command::new("tccutil").args(["reset", service, BUNDLE_ID]).output();
    }

    fn folders() -> Vec<(&'static str, std::path::PathBuf)> {
        let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) else {
            return Vec::new();
        };
        vec![
            ("Mesa", home.join("Desktop")),
            ("Documentos", home.join("Documents")),
            ("Transferências", home.join("Downloads")),
        ]
    }

    /// One datagram to the router: the first time, this is what shows macOS's Local Network
    /// prompt; once denied, it fails with "no route to host" (os error 65).
    fn local_network_denied() -> bool {
        let Ok(gateway) = netdev::get_default_gateway() else { return false };
        let Some(ip) = gateway.ipv4.first() else { return false };
        let Ok(socket) = std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0)) else {
            return false;
        };
        // Port 9 is "discard": nothing answers, nothing breaks.
        socket.send_to(b"rcd", (*ip, 9)).is_err_and(|e| e.raw_os_error() == Some(65))
    }

    fn translocated() -> Option<Issue> {
        let exe = std::env::current_exe().ok()?;
        exe.to_string_lossy().contains("/AppTranslocation/").then(|| Issue {
            title: "O app está rodando direto da pasta Transferências".into(),
            detail: "Assim o macOS o executa numa cópia temporária, que perde as permissões e não se atualiza. \
                     Arraste o RemoteClaudeDesk para a pasta Aplicativos e abra de lá."
                .into(),
            action: None,
        })
    }
}

#[cfg(windows)]
mod windows {
    use std::os::windows::process::CommandExt as _;
    use std::process::Command;

    use super::*;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const RULE_NAME: &str = "RemoteClaudeDesk";

    pub fn check() -> Vec<Issue> {
        match has_inbound_rule() {
            Some(false) => vec![Issue {
                title: "O firewall do Windows pode bloquear conexões".into(),
                detail: "Sem uma regra de entrada, computadores na mesma rede não encontram este. É preciso \
                         confirmar como administrador."
                    .into(),
                action: Some(Action::AllowFirewall),
            }],
            // Unknown (netsh missing or failed): do not nag.
            _ => Vec::new(),
        }
    }

    /// Whether some inbound rule names this executable. The rule Windows creates when the user
    /// answers its own prompt counts too; the output is localized, the path is not.
    fn has_inbound_rule() -> Option<bool> {
        let exe = std::env::current_exe().ok()?.to_string_lossy().to_lowercase();
        let out = Command::new("netsh")
            .args(["advfirewall", "firewall", "show", "rule", "name=all", "dir=in", "verbose"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).to_lowercase().contains(&exe))
    }

    /// Adds the rule through an elevated `netsh`, which shows the UAC prompt.
    pub fn allow_firewall() -> std::io::Result<()> {
        let exe = std::env::current_exe()?.to_string_lossy().replace('\'', "''");
        let args =
            format!("advfirewall firewall add rule name=\"{RULE_NAME}\" dir=in action=allow program=\"{exe}\" enable=yes profile=any");
        let script = format!("Start-Process netsh -Verb RunAs -WindowStyle Hidden -Wait -ArgumentList '{args}'");
        let status = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other("o pedido de administrador foi recusado"))
        }
    }
}
