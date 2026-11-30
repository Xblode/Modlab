//! Host and page link for a download the human already started.
//!
//! Both strings are addresses the embedded browser already had: the open
//! page, and the file URL the download event reported. Nothing here sends
//! a request or reads HTML. A mod id is kept only when it is already in
//! the page URL, so the Info panel can reopen that page.

/// What to store on the mod row. `source_host` is one of `nexus`,
/// `curseforge`, `modrinth`, `silverlock`, `other`, `unknown`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureOrigin {
    pub source_host: &'static str,
    pub page_url: Option<String>,
    /// The id the source gave the exact file (a Nexus `file_id`), read from the
    /// query of the page the browser was on. `None` when the page carried none.
    pub file_id: Option<String>,
}

/// `page` is the open page (`None` when the browser had no real page).
/// `file_url` is the download itself.
#[must_use]
pub fn capture_origin(page: Option<&str>, file_url: &str) -> CaptureOrigin {
    let page = page.and_then(http_url);
    let file = http_url(file_url);
    let page_kind = page.as_ref().and_then(|url| host_kind(url));
    let file_kind = file.as_ref().and_then(|url| host_kind(url));
    let source_host = page_kind
        .or(file_kind)
        .unwrap_or(if page.is_some() || file.is_some() {
            "other"
        } else {
            "unknown"
        });
    let page_url = page
        .as_ref()
        .and_then(canonical_page)
        .or_else(|| {
            page.as_ref()
                .and_then(|url| generic_page(url, file.as_ref()))
        })
        .or_else(|| file.as_ref().and_then(canonical_page));
    let file_id = page
        .as_ref()
        .filter(|url| host_kind(url) == Some("nexus"))
        .and_then(nexus_file_id);
    CaptureOrigin {
        source_host,
        page_url,
        file_id,
    }
}

fn http_url(raw: &str) -> Option<url::Url> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("about:blank") {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    Some(parsed)
}

fn host_kind(url: &url::Url) -> Option<&'static str> {
    let host = url.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    if host == "nexusmods.com"
        || host.ends_with(".nexusmods.com")
        || host == "nexus-cdn.com"
        || host.ends_with(".nexus-cdn.com")
    {
        return Some("nexus");
    }
    if host == "curseforge.com"
        || host.ends_with(".curseforge.com")
        || host == "forgecdn.net"
        || host.ends_with(".forgecdn.net")
    {
        return Some("curseforge");
    }
    if host == "modrinth.com" || host.ends_with(".modrinth.com") {
        return Some("modrinth");
    }
    if host == "silverlock.org" || host.ends_with(".silverlock.org") {
        return Some("silverlock");
    }
    None
}

fn segments(url: &url::Url) -> Vec<String> {
    url.path_segments()
        .map(|parts| {
            parts
                .filter(|part| !part.is_empty())
                .map(|part| part.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn canonical_page(url: &url::Url) -> Option<String> {
    match host_kind(url) {
        Some("nexus") => nexus_page(url),
        Some("curseforge") => curseforge_page(url),
        Some("modrinth") => modrinth_page(url),
        _ => None,
    }
}

fn nexus_page(url: &url::Url) -> Option<String> {
    let parts = segments(url);
    if parts.len() < 3 || !parts[1].eq_ignore_ascii_case("mods") {
        return None;
    }
    if !parts[2].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "https://www.nexusmods.com/{}/mods/{}",
        parts[0], parts[2]
    ))
}

/// The `file_id` of a Nexus page address (`…/mods/123?tab=files&file_id=456`),
/// only when it is plain digits: it ends up in a link later, so nothing else
/// is ever kept.
fn nexus_file_id(url: &url::Url) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == "file_id")
        .map(|(_, value)| value.into_owned())
        .filter(|value| is_plain_id(value))
}

fn is_plain_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 12 && value.bytes().all(|b| b.is_ascii_digit())
}

/// The page « Retélécharger » opens, built from what the download recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionPage {
    /// The files tab of the mod aimed at the exact file that was downloaded.
    Exact(String),
    /// The page of the mod only (no file id was recorded, or the source is
    /// not one that can aim at a file).
    ModPage(String),
}

impl VersionPage {
    #[must_use]
    pub fn url(&self) -> &str {
        match self {
            Self::Exact(url) | Self::ModPage(url) => url,
        }
    }
}

/// Build the link to open so the human can download the file again, from the
/// mod page and the file id stored when the first download started. Nothing
/// is requested and the expiring download link is never used.
///
/// - Nexus mod page and a file id: `<page>?tab=files&file_id=<id>` (the files
///   tab aimed at that file; the human clicks « Download » there).
/// - Any other page (Nexus without an id, CurseForge, Modrinth, a plain site):
///   the page as stored.
/// - No usable page: `None` (the interface says the link is unknown).
#[must_use]
pub fn version_page(page_url: Option<&str>, file_id: Option<&str>) -> Option<VersionPage> {
    let page = http_url(page_url?)?;
    if host_kind(&page) == Some("nexus") {
        if let (Some(canonical), Some(id)) =
            (nexus_page(&page), file_id.filter(|id| is_plain_id(id)))
        {
            return Some(VersionPage::Exact(format!(
                "{canonical}?tab=files&file_id={id}"
            )));
        }
    }
    Some(VersionPage::ModPage(page.to_string()))
}

fn curseforge_page(url: &url::Url) -> Option<String> {
    let parts = segments(url);
    if parts.len() < 3 || parts[0].eq_ignore_ascii_case("api") {
        return None;
    }
    let slug = &parts[2];
    if slug.eq_ignore_ascii_case("search") || is_archive_name(slug) {
        return None;
    }
    Some(format!(
        "https://www.curseforge.com/{}/{}/{}",
        parts[0], parts[1], slug
    ))
}

fn modrinth_page(url: &url::Url) -> Option<String> {
    const KINDS: &[&str] = &[
        "mod",
        "modpack",
        "plugin",
        "datapack",
        "resourcepack",
        "shader",
    ];
    let parts = segments(url);
    if parts.len() < 2 {
        return None;
    }
    if !KINDS.iter().any(|kind| parts[0].eq_ignore_ascii_case(kind)) {
        return None;
    }
    let slug = &parts[1];
    if slug.eq_ignore_ascii_case("version") || is_archive_name(slug) {
        return None;
    }
    Some(format!("https://modrinth.com/{}/{}", parts[0], slug))
}

fn generic_page(page: &url::Url, file: Option<&url::Url>) -> Option<String> {
    if is_archive_name(page.path()) {
        return None;
    }
    let cleaned = without_query(page);
    if let Some(file) = file {
        if cleaned == without_query(file) {
            return None;
        }
    }
    Some(cleaned)
}

fn without_query(url: &url::Url) -> String {
    let mut cleaned = url.clone();
    cleaned.set_query(None);
    cleaned.set_fragment(None);
    cleaned.to_string()
}

fn is_archive_name(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".zip", ".jar", ".7z", ".rar", ".exe", ".msi"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nexus_page_and_a_cdn_file_keep_the_mod_page() {
        let origin = capture_origin(
            Some("https://www.nexusmods.com/skyrimspecialedition/mods/123?tab=files"),
            "https://cf-files.nexusmods.com/cdn/123/lux.7z",
        );
        assert_eq!(origin.source_host, "nexus");
        assert_eq!(
            origin.page_url.as_deref(),
            Some("https://www.nexusmods.com/skyrimspecialedition/mods/123")
        );
    }

    #[test]
    fn curseforge_and_modrinth_pages_drop_the_file_tail() {
        let curse = capture_origin(
            Some("https://www.curseforge.com/minecraft/mc-mods/jei/files/6000900"),
            "https://edge.forgecdn.net/files/6000/900/jei.jar",
        );
        assert_eq!(curse.source_host, "curseforge");
        assert_eq!(
            curse.page_url.as_deref(),
            Some("https://www.curseforge.com/minecraft/mc-mods/jei")
        );

        let modrinth = capture_origin(
            Some("https://modrinth.com/mod/sodium/version/mc1.16.5-0.2.0"),
            "https://cdn.modrinth.com/data/abc/versions/def/sodium.jar",
        );
        assert_eq!(modrinth.source_host, "modrinth");
        assert_eq!(
            modrinth.page_url.as_deref(),
            Some("https://modrinth.com/mod/sodium")
        );
    }

    #[test]
    fn silverlock_keeps_the_open_page_and_a_cdn_alone_has_no_page() {
        let silver = capture_origin(
            Some("https://skse.silverlock.org/"),
            "https://skse.silverlock.org/skse64.7z",
        );
        assert_eq!(silver.source_host, "silverlock");
        assert_eq!(
            silver.page_url.as_deref(),
            Some("https://skse.silverlock.org/")
        );

        let cdn = capture_origin(
            None,
            "https://cdn.modrinth.com/data/abc/versions/def/sodium.jar",
        );
        assert_eq!(cdn.source_host, "modrinth");
        assert_eq!(cdn.page_url, None);

        let blank = capture_origin(Some("about:blank"), "https://example.com/notes.7z");
        assert_eq!(blank.source_host, "other");
        assert_eq!(blank.page_url, None);

        let none = capture_origin(None, "");
        assert_eq!(none.source_host, "unknown");
        assert_eq!(none.page_url, None);
    }

    #[test]
    fn the_file_id_is_read_from_the_nexus_page_the_browser_was_on() {
        let origin = capture_origin(
            Some("https://www.nexusmods.com/skyrimspecialedition/mods/123?tab=files&file_id=456"),
            "https://cf-files.nexusmods.com/cdn/1704/123/lux-123-1-0-1700000000.7z?expires=1",
        );
        assert_eq!(origin.file_id.as_deref(), Some("456"));
        // The stored page stays the plain mod page (no query).
        assert_eq!(
            origin.page_url.as_deref(),
            Some("https://www.nexusmods.com/skyrimspecialedition/mods/123")
        );

        let other_order = capture_origin(
            Some("https://www.nexusmods.com/skyrimspecialedition/mods/123?file_id=789&nmm=1&tab=files"),
            "https://cf-files.nexusmods.com/cdn/x.7z",
        );
        assert_eq!(other_order.file_id.as_deref(), Some("789"));
    }

    #[test]
    fn no_file_id_when_the_page_has_none_or_is_not_nexus_or_is_not_plain_digits() {
        let plain = capture_origin(
            Some("https://www.nexusmods.com/skyrimspecialedition/mods/123?tab=files"),
            "https://cf-files.nexusmods.com/cdn/x.7z",
        );
        assert_eq!(plain.file_id, None);

        let curse = capture_origin(
            Some("https://www.curseforge.com/minecraft/mc-mods/jei/files/6000900?file_id=12"),
            "https://edge.forgecdn.net/files/6000/900/jei.jar",
        );
        assert_eq!(curse.file_id, None, "only Nexus pages carry a file_id");

        for bad in ["", "12a", "../1", "1%2F2", "1234567890123"] {
            let origin = capture_origin(
                Some(&format!(
                    "https://www.nexusmods.com/skyrimspecialedition/mods/123?file_id={bad}"
                )),
                "https://cf-files.nexusmods.com/cdn/x.7z",
            );
            assert_eq!(origin.file_id, None, "{bad:?} is not an id");
        }
        // The id is never taken from the download address, only from the page.
        let from_cdn = capture_origin(None, "https://cf-files.nexusmods.com/cdn/x.7z?file_id=5");
        assert_eq!(from_cdn.file_id, None);
    }

    #[test]
    fn a_nexus_line_with_a_file_id_opens_the_files_tab_aimed_at_that_file() {
        let page = Some("https://www.nexusmods.com/skyrimspecialedition/mods/12604");
        assert_eq!(
            version_page(page, Some("34567")),
            Some(VersionPage::Exact(
                "https://www.nexusmods.com/skyrimspecialedition/mods/12604?tab=files&file_id=34567"
                    .to_string()
            ))
        );
    }

    #[test]
    fn a_nexus_line_without_a_file_id_falls_back_to_the_page_of_the_mod() {
        let page = "https://www.nexusmods.com/skyrimspecialedition/mods/12604";
        for no_id in [None, Some(""), Some("not-a-number"), Some("12 34")] {
            assert_eq!(
                version_page(Some(page), no_id),
                Some(VersionPage::ModPage(page.to_string())),
                "{no_id:?}"
            );
        }
        assert_eq!(version_page(Some(page), None).unwrap().url(), page);
    }

    #[test]
    fn other_sources_open_their_page_even_with_an_id_and_an_unknown_page_gives_nothing() {
        let curse = "https://www.curseforge.com/minecraft/mc-mods/jei";
        assert_eq!(
            version_page(Some(curse), Some("55")),
            Some(VersionPage::ModPage(curse.to_string()))
        );
        let modrinth = "https://modrinth.com/mod/sodium";
        assert_eq!(
            version_page(Some(modrinth), None),
            Some(VersionPage::ModPage(modrinth.to_string()))
        );
        assert_eq!(version_page(None, Some("55")), None);
        assert_eq!(version_page(Some("  "), Some("55")), None);
        assert_eq!(version_page(Some("javascript:alert(1)"), None), None);
        assert_eq!(version_page(Some("file:///C:/secret"), None), None);
    }
}
