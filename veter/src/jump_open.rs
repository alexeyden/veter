//! Desktop actions are only dispatched by the GUI after a user gesture.
//! Receiving a declaration or restoring a daemon snapshot never opens anything.
use crate::vge::VgeState;
use url::Url;
use vge_protocol::jump::JumpAction;

enum DesktopTarget {
    Web(Url),
    Image(u32, u32, Vec<u8>),
}

fn resolve(state: &VgeState, action: &JumpAction) -> Option<DesktopTarget> {
    match action {
        JumpAction::Client => None,
        JumpAction::Web(raw) => {
            let url = Url::parse(raw).ok()?;
            (matches!(url.scheme(), "http" | "https") && url.has_host())
                .then_some(DesktopTarget::Web(url))
        }
        JumpAction::Image(id) => {
            let image = state.shared.images.get(id)?;
            let (w, h, bytes) = crate::crop_uploaded_image(image, None)?;
            Some(DesktopTarget::Image(w, h, bytes))
        }
    }
}

fn save_png(w: u32, h: u32, bytes: &[u8]) -> image::ImageResult<tempfile::NamedTempFile> {
    use image::ImageEncoder;
    let mut file = tempfile::Builder::new()
        .prefix("veter-")
        .suffix(".png")
        .tempfile()?;
    image::codecs::png::PngEncoder::new(file.as_file_mut()).write_image(
        bytes,
        w,
        h,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(file)
}

pub fn launch(state: &VgeState, action: &JumpAction) {
    let Some(target) = resolve(state, action) else {
        return;
    };
    std::thread::spawn(move || match target {
        DesktopTarget::Web(url) => {
            if let Err(error) = opener::open_browser(url.as_str()) {
                eprintln!("veter: could not open web link: {error}");
            }
        }
        DesktopTarget::Image(w, h, bytes) => match save_png(w, h, &bytes) {
            Ok(file) => {
                if let Err(error) = opener::open(file.path()) {
                    eprintln!("veter: could not open image: {error}");
                } else {
                    // The launcher may return before the viewer reads the file.
                    std::thread::sleep(std::time::Duration::from_secs(60));
                }
            }
            Err(error) => eprintln!("veter: could not prepare image: {error}"),
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_web_urls_and_uploaded_images_are_desktop_targets() {
        let engine = crate::vge::VgeEngine::new((9, 20), 1.0);
        let state = &engine.state;
        for value in [
            "file:///tmp/test",
            "javascript:alert(1)",
            "https://",
            "mailto:a@b",
        ] {
            assert!(resolve(state, &JumpAction::Web(value.into())).is_none());
        }
        assert!(matches!(
            resolve(state, &JumpAction::Web("https://example.org".into())),
            Some(DesktopTarget::Web(_))
        ));
        assert!(resolve(state, &JumpAction::Client).is_none());
        assert!(resolve(state, &JumpAction::Image("/tmp/file".into())).is_none());
        let file = save_png(1, 1, &[1, 2, 3, 255]).unwrap();
        assert_eq!(
            image::open(file.path()).unwrap().into_rgba8().as_raw(),
            &[1, 2, 3, 255]
        );
    }
}
