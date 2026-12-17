//! Opening a link from a message in the system browser.
//!
//! The message page is a sandboxed iframe that reports link clicks to the app. The URL comes from
//! mail, so it is untrusted: only `http`, `https` and `mailto` links are opened, and the check
//! happens here, not in the page.

use crate::downloads;
use crate::gmail::Error;
use url::Url;

/// Longest link that is opened. Longer ones are refused, not cut.
const MAX_LINK_LENGTH: usize = 4096;

/// Parses `link` and accepts it only when it opens a web page or a mail client.
fn validate(link: &str) -> Result<Url, Error> {
    if link.len() > MAX_LINK_LENGTH {
        return Err(Error::BadRequest);
    }
    let url = Url::parse(link.trim()).map_err(|_| Error::BadRequest)?;
    match url.scheme() {
        "http" | "https" if url.host_str().is_some() => Ok(url),
        "mailto" => Ok(url),
        _ => Err(Error::BadRequest),
    }
}

/// Starts the system's handler for `url` (a link, or the path of a folder) and does not wait for it.
pub fn open_external(url: &str) -> Result<(), Error> {
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .spawn()
            .map(drop)
            .map_err(|e| Error::Other(format!("cannot open it: {e}")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = url;
        Err(Error::Other(
            "Opening links is not supported on this platform yet.".into(),
        ))
    }
}

/// Opens a link from a message in the system browser. Refuses anything but web and mail links.
#[tauri::command]
pub fn open_link(url: String) -> Result<(), Error> {
    let url = validate(&url)?;
    open_external(url.as_str())
}

/// Opens a folder in the system's file manager. Only a folder inside the Downloads folder, or the
/// folder of a file inside it, is accepted (see `downloads::folder_to_show`); a file is never
/// opened.
#[tauri::command]
pub fn show_folder(app: tauri::AppHandle, path: String) -> Result<(), Error> {
    let downloads = downloads::downloads_dir(&app)?;
    let folder = downloads::folder_to_show(&downloads, std::path::Path::new(&path))?;
    let folder = folder
        .to_str()
        .ok_or_else(|| Error::Other("That folder name cannot be opened.".into()))?;
    open_external(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_and_mail_links_are_accepted() {
        for link in [
            "https://example.com/a?b=1#c",
            "http://example.com",
            "HTTPS://EXAMPLE.COM/",
            "  https://example.com/  ",
            "mailto:a@example.com",
            "mailto:a@example.com?subject=Hi%20there",
        ] {
            assert!(validate(link).is_ok(), "{link}");
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for link in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "file:///etc/passwd",
            "ftp://example.com/",
            "tel:+123",
            "vbscript:x",
            "about:blank",
            "//example.com/",
            "/relative",
            "example.com",
            "https://",
            "-oProxyCommand=evil",
            "--help",
            "",
            "   ",
        ] {
            assert!(
                matches!(validate(link), Err(Error::BadRequest)),
                "{link:?} must be refused"
            );
        }
    }

    #[test]
    fn extra_slashes_are_normalized_as_the_url_standard_says() {
        assert_eq!(
            validate("http:///host/x").unwrap().as_str(),
            "http://host/x"
        );
    }

    #[test]
    fn a_very_long_link_is_refused() {
        let long = format!("https://example.com/{}", "a".repeat(MAX_LINK_LENGTH));
        assert!(matches!(validate(&long), Err(Error::BadRequest)));
        let ok = format!("https://example.com/{}", "a".repeat(1000));
        assert!(validate(&ok).is_ok());
    }

    #[test]
    fn the_validated_url_never_starts_with_a_dash() {
        // `xdg-open` would read such a value as an option.
        for link in ["https://example.com", "mailto:a@b.example"] {
            assert!(!validate(link).unwrap().as_str().starts_with('-'));
        }
    }
}
