use bevy::asset::io::{AssetSourceId, Reader};
use bevy::asset::{AssetLoader, AssetPath, LoadContext};
use bevy::prelude::*;
use bevy_cef_core::prelude::CefResponse;
use std::path::Path;

pub struct LocalSchemeAssetLoaderPlugin;

impl Plugin for LocalSchemeAssetLoaderPlugin {
    fn build(&self, app: &mut App) {
        app.register_type::<CefResponse>()
            .register_type::<CefResponseHandle>()
            .init_asset::<CefResponse>()
            .init_asset_loader::<CefResponseAssetLoader>();
    }
}

#[derive(Component, Reflect, Debug, Clone)]
#[reflect(Component, Debug)]
pub struct CefResponseHandle(pub Handle<CefResponse>);

#[derive(Default, TypePath)]
pub struct CefResponseAssetLoader;

impl AssetLoader for CefResponseAssetLoader {
    type Asset = CefResponse;
    type Settings = ();
    type Error = std::io::Error;

    async fn load(
        &self,
        reader: &mut dyn Reader,
        _: &Self::Settings,
        load_context: &mut LoadContext<'_>,
    ) -> std::result::Result<Self::Asset, Self::Error> {
        respond(load_context.path().path(), reader).await
    }

    fn extensions(&self) -> &[&str] {
        PAGE_EXTENSIONS
    }
}

/// The files only a page reads. Bevy picks a loader by a file's extension alone, whatever type is
/// asked for, so the loader has these and no other: with an image's or a sound's it would take
/// the app's own.
const PAGE_EXTENSIONS: &[&str] = &["htm", "html", "xhtml", "css", "js", "wasm"];

/// The file at `path` as a page is answered with it. A page's own files are assets of ours, so an
/// edit of one reloads the page; any other is read as its bytes.
pub(crate) fn load_response(assets: &AssetServer, path: String) -> Handle<CefResponse> {
    let path = AssetPath::from(path);
    let extension = path.path().extension().and_then(|e| e.to_str());
    if extension.is_some_and(|e| PAGE_EXTENSIONS.contains(&e)) {
        return assets.load(path);
    }
    let server = assets.clone();
    assets.add_async(async move {
        let source = server
            .get_source(AssetSourceId::from(path.source().clone_owned()))
            .map_err(std::io::Error::other)?;
        let mut reader = source
            .reader()
            .read(path.path_cow())
            .await
            .map_err(std::io::Error::other)?;
        respond(path.path(), &mut *reader).await
    })
}

async fn respond(path: &Path, reader: &mut dyn Reader) -> std::io::Result<CefResponse> {
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await?;
    Ok(CefResponse {
        mime_type: get_mime_type(path).unwrap_or("text/html").to_string(),
        status_code: 200,
        data,
    })
}

const EXTENSION_MAP: &[(&[&str], &str)] = &[
    (&["htm", "html"], "text/html"),
    (&["txt"], "text/plain"),
    (&["css"], "text/css"),
    (&["csv"], "text/csv"),
    (&["js"], "text/javascript"),
    (&["jpeg", "jpg"], "image/jpeg"),
    (&["png"], "image/png"),
    (&["gif"], "image/gif"),
    (&["bmp"], "image/bmp"),
    (&["svg"], "image/svg+xml"),
    (&["json"], "application/json"),
    (&["pdf"], "application/pdf"),
    (&["zip"], "application/zip"),
    (&["lzh"], "application/x-lzh"),
    (&["tar"], "application/x-tar"),
    (&["wasm"], "application/wasm"),
    (&["mp3"], "audio/mp3"),
    (&["mp4"], "video/mp4"),
    (&["mpeg"], "video/mpeg"),
    (&["ogg"], "audio/ogg"),
    (&["opus"], "audio/opus"),
    (&["webm"], "video/webm"),
    (&["flac"], "audio/flac"),
    (&["wav"], "audio/wav"),
    (&["m4a"], "audio/mp4"),
    (&["mov"], "video/quicktime"),
    (&["wmv"], "video/x-ms-wmv"),
    (&["mpg", "mpeg"], "video/mpeg"),
    (&["mpeg"], "video/mpeg"),
    (&["aac"], "audio/aac"),
    (&["abw"], "application/x-abiword"),
    (&["arc"], "application/x-freearc"),
    (&["avi"], "video/m-msvideo"),
    (&["azw"], "application/vnd.amazon.ebook"),
    (&["bin"], "application/octet-stream"),
    (&["bz"], "application/x-bzip"),
    (&["bz2"], "application/x-bzip2"),
    (&["csh"], "application/x-csh"),
    (&["doc"], "application/msword"),
    (
        &["docx"],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (&["eot"], "application/vnd.ms-fontobject"),
    (&["epub"], "application/epub+zip"),
    (&["gz"], "application/gzip"),
    (&["ico"], "image/vnd.microsoft.icon"),
    (&["ics"], "text/calendar"),
    (&["jar"], "application/java-archive"),
    (&["jpeg", "jpg"], "image/jpeg"),
    (&["mid", "midi"], "audio/midi"),
    (&["mpkg"], "application/vnd.apple.installer+xml"),
    (&["odp"], "application/vnd.oasis.opendocument.presentation"),
    (&["ods"], "application/vnd.oasis.opendocument.spreadsheet"),
    (&["odt"], "application/vnd.oasis.opendocument.text"),
    (&["oga"], "audio/ogg"),
    (&["ogv"], "video/ogg"),
    (&["ogx"], "application/ogg"),
    (&["otf"], "font/otf"),
    (&["ppt"], "application/vnd.ms-powerpoint"),
    (
        &["pptx"],
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (&["rar"], "application/vnd.rar"),
    (&["rtf"], "application/rtf"),
    (&["sh"], "application/x-sh"),
    (&["swf"], "application/x-shockwave-flash"),
    (&["tif", "tiff"], "image/tiff"),
    (&["ttf"], "font/ttf"),
    (&["vsd"], "application/vnd.visio"),
    (&["wav"], "audio/wav"),
    (&["weba"], "audio/webm"),
    (&["webm"], "video/web"),
    (&["woff"], "font/woff"),
    (&["woff2"], "font/woff2"),
    (&["xhtml"], "application/xhtml+xml"),
    (&["xls"], "application/vnd.ms-excel"),
    (
        &["xlsx"],
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (&["xml"], "application/xml"),
    (&["xul"], "application/vnd.mozilla.xul+xml"),
    (&["7z"], "application/x-7z-compressed"),
];

fn get_mime_type(path: &Path) -> Option<&str> {
    let ext = path.extension()?.to_str()?;
    EXTENSION_MAP
        .iter()
        .find(|(extensions, _)| extensions.iter().any(|e| e == &ext))
        .map(|(_, mime)| *mime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::asset::io::memory::{Dir, MemoryAssetReader};
    use bevy::asset::io::{AssetSourceBuilder, AssetSourceId};

    /// A page is given its picture as the file's bytes, and the loader leaves pictures to the app.
    #[test]
    fn a_picture_is_its_bytes_and_a_page_is_an_asset() {
        let dir = Dir::default();
        dir.insert_asset(Path::new("a.png"), b"picture".to_vec());
        dir.insert_asset(Path::new("a.html"), b"page".to_vec());
        let mut app = App::new();
        let root = dir.clone();
        app.register_asset_source(
            AssetSourceId::Default,
            AssetSourceBuilder::new(move || Box::new(MemoryAssetReader { root: root.clone() })),
        )
        .add_plugins((
            TaskPoolPlugin::default(),
            AssetPlugin::default(),
            LocalSchemeAssetLoaderPlugin,
        ));
        let assets = app.world().resource::<AssetServer>().clone();
        for (file, mime, data) in [
            ("a.png", "image/png", &b"picture"[..]),
            ("a.html", "text/html", b"page"),
        ] {
            let handle = load_response(&assets, file.into());
            let since = std::time::Instant::now();
            while app
                .world()
                .resource::<Assets<CefResponse>>()
                .get(&handle)
                .is_none()
            {
                assert!(
                    since.elapsed().as_secs() < 20,
                    "{file}: {:?}",
                    assets.load_state(&handle)
                );
                app.update();
            }
            let given = app
                .world()
                .resource::<Assets<CefResponse>>()
                .get(&handle)
                .unwrap();
            assert_eq!((given.mime_type.as_str(), &given.data[..]), (mime, data));
        }
        assert!(!CefResponseAssetLoader.extensions().contains(&"png"));
    }
}
