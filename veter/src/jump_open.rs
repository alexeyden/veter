//! Desktop dispatch runs only after a gesture in the focused pane.
use url::Url;

fn browser_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    (vge_protocol::jump::web_url(value) && url.has_host()).then_some(url)
}

pub fn launch(value: &str) {
    if let Some(url) = browser_url(value) {
        std::thread::spawn(move || {
            if let Err(error) = opener::open_browser(url.as_str()) {
                eprintln!("veter: could not open web link: {error}");
            }
        });
    }
}

/// A client connected over a PTY can be remote even when its parent is
/// local (vmux, SSH, or a reattached daemon). Confirm host paths here.
pub fn requested(value: &str) {
    let Ok(url) = Url::parse(value) else { return };
    if url.scheme() != "file" {
        return launch(value);
    }
    let Ok(path) = url.to_file_path() else { return };
    if !path.is_absolute() || path.to_string_lossy().chars().any(char::is_control) {
        return;
    }
    std::thread::spawn(move || {
        let reply = rfd::MessageDialog::new()
            .set_title("Open a file on this computer?")
            .set_description(format!(
                "A terminal application wants to open\n{}",
                path.display()
            ))
            .set_buttons(rfd::MessageButtons::YesNo)
            .show();
        if reply == rfd::MessageDialogResult::Yes && path.is_file() {
            if let Err(error) = opener::open(&path) {
                eprintln!("veter: could not open file: {error}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_web_targets_open_directly() {
        for url in [
            "file:///tmp/test",
            "javascript:alert(1)",
            "https://",
            "paper://image/7",
            "mailto:a@b",
        ] {
            assert!(browser_url(url).is_none());
        }
        assert!(browser_url("https://example.org").is_some());
    }
}
