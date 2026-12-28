fn main() {
    // Embed the HUD window icon (assets/cooskydive.ico, generated from the
    // same voiceControlLogo.png the window uses) as the exe icon on Windows.
    // Other platforms have no exe-icon concept; the block is a no-op there.
    #[cfg(target_os = "windows")]
    {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/cooskydive.ico");
        res.compile().expect("failed to embed exe icon");
    }
}
