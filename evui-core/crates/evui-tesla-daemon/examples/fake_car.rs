//! Bench stand-in for the car's `com.tesla.Debug` service. Answers from a file with `name=value` lines that the test
//! script rewrites; a name that is missing counts as not existing, except that cameras and warnings default to off.
//!
//! It also takes the request to play the phone, unless the file says `stubborn=1`.
//!
//! `fake_car <file>`

struct Values(std::path::PathBuf);

#[zbus::interface(name = "com.tesla.Debug")]
impl Values {
    #[zbus(name = "get_data_value")]
    fn get_data_value(&self, name: &str) -> (bool, String) {
        let text = std::fs::read_to_string(&self.0).unwrap_or_default();
        let set = text.lines().filter_map(|l| l.split_once('=')).find(|(n, _)| *n == name);
        match set {
            Some((_, value)) => (true, value.to_owned()),
            None => (name != "VAPI_shiftState", "false".to_owned()),
        }
    }
}

struct Screen(std::path::PathBuf);

#[zbus::interface(name = "com.tesla.CenterDisplayDbus")]
impl Screen {
    #[zbus(name = "handleBrowseMediaSourceChanged")]
    fn browse_media_source(&self, source: &str) {
        let text = std::fs::read_to_string(&self.0).unwrap_or_default();
        if text.contains("stubborn=1") {
            return;
        }
        let kept = text.lines().filter(|l| !l.starts_with("GUI_mediaNowPlayingSource=")).collect::<Vec<_>>().join("\n");
        let next = self.0.with_extension("next");
        let _ = std::fs::write(&next, format!("{kept}\nGUI_mediaNowPlayingSource={source}\n"));
        let _ = std::fs::rename(next, &self.0);
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let file = std::env::args().nth(1).ok_or("usage: fake_car <file>")?;
    let file = std::path::PathBuf::from(file);
    let _bus = zbus::connection::Builder::system()
        .name("com.tesla.Debug")
        .name("com.tesla.CenterDisplayDbus")
        .serve_at("/Debug", Values(file.clone()))
        .serve_at("/CenterDisplayDbus", Screen(file))
        .build()
        .await?;
    std::future::pending().await
}
