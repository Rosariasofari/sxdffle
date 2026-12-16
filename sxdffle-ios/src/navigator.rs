use ruffle_frontend_utils::backends::navigator::NavigatorInterface;
use std::fs::File;
use std::path::Path;
use url::Url;

#[derive(Clone)]
pub struct IosNavigatorInterface;

impl NavigatorInterface for IosNavigatorInterface {
    fn navigate_to_website(&self, url: Url) {
        log::info!("SXDffle iOS: navigate_to_website {}", url);
    }

    async fn open_file(&self, path: &Path) -> std::io::Result<File> {
        File::open(path)
    }

    async fn confirm_socket(&self, host: &str, port: u16) -> bool {
        log::info!("SXDffle iOS socket: allowing {host}:{port}");
        true
    }
}
