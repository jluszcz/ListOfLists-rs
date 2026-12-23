use crate::{ListOfLists, s3util};
use anyhow::{Context, Result};
use log::{debug, trace};
use minify_html::Cfg;
use minijinja::value::Serde;
use minijinja::{Environment, Error, State, Value, context};
use regex::Regex;
use std::sync::LazyLock;
use std::{
    path::{Path, PathBuf},
    str,
};
use tokio::fs;

pub const SITE_INDEX_TEMPLATE: &str = "index.template";
const SITE_INDEX: &str = "index.html";

// Browsers revalidate on every visit, because an invalidation can't reach them. CloudFront keeps
// the page for a day, because an invalidation follows each render; the day bounds how long the old
// page is served if one fails. `no-cache` would instead leave the edge lifetime to the
// distribution's minimum TTL.
const HTML_CACHE_CONTROL: &str = "public, max-age=0, s-maxage=86400";

const DIV_ID_SAFE: &str = "div_id_safe";
const OPTIMIZE_IMPORT: &str = "optimize_import";

pub enum Io {
    S3 {
        s3_client: aws_sdk_s3::Client,
        generator_bucket: String,
        site_bucket: String,
    },
    LocalFile {
        generator_path: PathBuf,
        site_path: PathBuf,
    },
}

impl Io {
    pub fn new(
        site_url: String,
        generator_bucket: String,
        s3_client: Option<aws_sdk_s3::Client>,
    ) -> Self {
        match s3_client {
            Some(s3_client) => Self::S3 {
                s3_client,
                generator_bucket,
                site_bucket: site_url,
            },
            None => Self::LocalFile {
                generator_path: Path::new("buckets").join(generator_bucket),
                site_path: Path::new("buckets").join(site_url),
            },
        }
    }

    // The template is shared across sites, so any Io for the same generator
    // bucket reads the same template.
    pub async fn read_template(&self) -> Result<String> {
        self.read(SITE_INDEX_TEMPLATE)
            .await
            .with_context(|| format!("read {SITE_INDEX_TEMPLATE}"))
    }

    async fn read(&self, target: &str) -> Result<String> {
        match self {
            Io::S3 {
                s3_client,
                generator_bucket,
                ..
            } => {
                let bytes = s3util::get(s3_client, generator_bucket, target).await?;
                let s = str::from_utf8(&bytes)
                    .with_context(|| format!("{target} from {generator_bucket} is not UTF-8"))?;
                Ok(s.into())
            }

            Io::LocalFile { generator_path, .. } => {
                let path = generator_path.join(target);
                debug!("Reading {path:?}");
                fs::read_to_string(&path)
                    .await
                    .with_context(|| format!("read {path:?}"))
            }
        }
    }

    async fn write(&self, target: &str, content: Vec<u8>) -> Result<()> {
        match self {
            Io::S3 {
                s3_client,
                site_bucket,
                ..
            } => {
                s3util::put(
                    s3_client,
                    site_bucket,
                    target,
                    "text/html",
                    HTML_CACHE_CONTROL,
                    content,
                )
                .await
            }

            Io::LocalFile { site_path, .. } => {
                let path = site_path.join(target);
                debug!("Writing to {path:?}");
                fs::create_dir_all(site_path)
                    .await
                    .with_context(|| format!("create dir {site_path:?}"))?;
                fs::write(&path, content)
                    .await
                    .with_context(|| format!("write {path:?}"))
            }
        }
    }
}

async fn read_list(io: &Io, site_url: &str) -> Result<ListOfLists> {
    let key = format!("{site_url}.json");
    let content = io.read(&key).await.with_context(|| format!("read {key}"))?;
    let list_of_lists: ListOfLists = serde_json::from_str(content.as_str())
        .with_context(|| format!("parse {key} as ListOfLists"))?;
    trace!("{list_of_lists:?}");

    list_of_lists
        .validate()
        .with_context(|| format!("validate {key}"))
}

fn div_id_safe(_: &State, value: String) -> Result<String, Error> {
    Ok(sanitized_div_id(value))
}

pub(crate) fn sanitized_div_id<S>(value: S) -> String
where
    S: Into<String>,
{
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^_0-9A-Za-z]").unwrap());

    RE.replace_all(&value.into().replace(' ', "_"), "")
        .into_owned()
}

fn optimize_import(_: &State, value: String) -> Result<String, Error> {
    Ok(inner_optimize_import(value))
}

fn inner_optimize_import<S>(value: S) -> String
where
    S: Into<String>,
{
    static SCRIPT_TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)<script\b([^>]*)>"#).unwrap());
    // Match defer/async only as attribute names — preceded by start-of-attrs or
    // whitespace, followed by whitespace, '=', '/', or end-of-attrs — so values
    // like src="https://example.com/defer.js" don't trip this.
    static DEFER_OR_ASYNC_ATTR: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)(?:^|\s)(?:defer|async)(?:\s|=|/|$)").unwrap());
    static LINK_TAG: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)<link\b([^>]*)>"#).unwrap());
    static REL_STYLESHEET: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)\brel\s*=\s*["']?stylesheet["']?"#).unwrap());

    let value = SCRIPT_TAG
        .replace_all(&value.into(), |caps: &regex::Captures| {
            let attrs = &caps[1];
            if DEFER_OR_ASYNC_ATTR.is_match(attrs) {
                caps[0].to_string()
            } else {
                format!("<script defer{attrs}>")
            }
        })
        .into_owned();

    LINK_TAG
        .replace_all(&value, |caps: &regex::Captures| {
            let attrs = &caps[1];
            if !REL_STYLESHEET.is_match(attrs) {
                return caps[0].to_string();
            }
            let preload_attrs = REL_STYLESHEET.replace(attrs, r#"rel="preload" as="style""#);
            format!(
                r#"<link{preload_attrs} onload="this.onload=null;this.rel='stylesheet'"><noscript><link{attrs}></noscript>"#
            )
        })
        .into_owned()
}

pub fn build_environment(template: &str) -> Result<Environment<'_>> {
    let mut env = Environment::new();
    env.add_template(SITE_INDEX, template)
        .context("compile index template")?;
    env.add_filter(DIV_ID_SAFE, div_id_safe);
    env.add_filter(OPTIMIZE_IMPORT, optimize_import);
    Ok(env)
}

fn minify_site(site: &str) -> Vec<u8> {
    let mut cfg = Cfg::new();
    cfg.minify_css = true;
    cfg.minify_js = true;

    minify_html::minify(site.as_bytes(), &cfg)
}

pub async fn render_site(
    io: &Io,
    env: &Environment<'_>,
    site_url: &str,
    minify: bool,
) -> Result<()> {
    let list_of_lists = read_list(io, site_url).await?;

    let template = env
        .get_template(SITE_INDEX)
        .context("get compiled index template")?;

    debug!("Rendering {SITE_INDEX} for {site_url}");
    let site = template
        .render(context! { site_url, ..Value::from(Serde(&list_of_lists)) })
        .with_context(|| format!("render {SITE_INDEX} for {site_url}"))?;
    debug!("Rendered {SITE_INDEX} for {site_url}");

    let site = if minify {
        let original_size = site.len();
        debug!("Minifying {SITE_INDEX} for {site_url} (original size: {original_size})");

        let site = minify_site(&site);

        debug!(
            "Minified {SITE_INDEX} for {site_url}: {:.1}% (new size: {})",
            100.0 * (site.len() as f64 / original_size as f64),
            site.len()
        );

        site
    } else {
        site.as_bytes().to_vec()
    };

    io.write(SITE_INDEX, site)
        .await
        .with_context(|| format!("write {SITE_INDEX} for {site_url}"))
}

pub async fn update_site(
    site_url: String,
    generator_bucket: String,
    s3_client: Option<aws_sdk_s3::Client>,
    minify: bool,
) -> Result<()> {
    let io = Io::new(site_url.clone(), generator_bucket, s3_client);
    let template = io.read_template().await?;
    let env = build_environment(&template)?;
    render_site(&io, &env, &site_url, minify).await
}

#[cfg(test)]
mod test {
    use super::*;
    use aws_sdk_s3::operation::put_object::PutObjectOutput;
    use aws_smithy_mocks::{mock, mock_client};

    #[test]
    fn test_div_id_safe() {
        assert_eq!("foo_bar_baz", sanitized_div_id("foo, bar, baz"));
        assert_eq!("Foo_Bar_Baz", sanitized_div_id("Foo, Bar, Baz"));
        assert_eq!("foo_1234", sanitized_div_id("foo 1234"));
        assert_eq!("Foo_1234", sanitized_div_id("Foo 1234"));
        assert_eq!("1234", sanitized_div_id("1234"));
    }

    #[test]
    fn test_optimize_import_adds_defer() {
        assert_eq!(
            r#"<script defer src="https://example.com/a.js"></script>"#,
            inner_optimize_import(r#"<script src="https://example.com/a.js"></script>"#),
        );
    }

    #[test]
    fn test_optimize_import_preserves_existing_defer() {
        let input = r#"<script src="https://example.com/a.js" defer></script>"#;
        assert_eq!(input, inner_optimize_import(input));
    }

    #[test]
    fn test_optimize_import_skips_async() {
        let input = r#"<script src="https://example.com/a.js" async></script>"#;
        assert_eq!(input, inner_optimize_import(input));
    }

    #[test]
    fn test_optimize_import_ignores_defer_in_attribute_value() {
        // 'defer' appears inside an attribute value, not as an attribute name.
        let input = r#"<script src="https://example.com/defer.js"></script>"#;
        let expected = r#"<script defer src="https://example.com/defer.js"></script>"#;
        assert_eq!(expected, inner_optimize_import(input));
    }

    #[test]
    fn test_optimize_import_handles_multiple_scripts() {
        let input = concat!(
            r#"<script src="https://example.com/a.js"></script>"#,
            r#"<script src="https://example.com/b.js" defer></script>"#,
        );
        let expected = concat!(
            r#"<script defer src="https://example.com/a.js"></script>"#,
            r#"<script src="https://example.com/b.js" defer></script>"#,
        );
        assert_eq!(expected, inner_optimize_import(input));
    }

    #[test]
    fn test_optimize_import_handles_multi_line_script() {
        let input = "<script\n    src=\"https://example.com/a.js\"\n    integrity=\"sha384-abc\"\n    crossorigin=\"anonymous\"></script>";
        let expected = "<script defer\n    src=\"https://example.com/a.js\"\n    integrity=\"sha384-abc\"\n    crossorigin=\"anonymous\"></script>";
        assert_eq!(expected, inner_optimize_import(input));
    }

    #[test]
    fn test_optimize_import_rewrites_stylesheet_link() {
        let input = r#"<link rel="stylesheet" href="https://example.com/a.css" integrity="sha384-abc" crossorigin="anonymous">"#;
        let expected = concat!(
            r#"<link rel="preload" as="style" href="https://example.com/a.css" integrity="sha384-abc" crossorigin="anonymous" onload="this.onload=null;this.rel='stylesheet'">"#,
            r#"<noscript><link rel="stylesheet" href="https://example.com/a.css" integrity="sha384-abc" crossorigin="anonymous"></noscript>"#,
        );
        assert_eq!(expected, inner_optimize_import(input));
    }

    #[test]
    fn test_optimize_import_leaves_non_stylesheet_link_unchanged() {
        let input = r#"<link rel="icon" href="favicon.ico">"#;
        assert_eq!(input, inner_optimize_import(input));
    }

    #[tokio::test]
    async fn test_html_upload_is_revalidated_by_browsers_and_cached_at_the_edge() -> Result<()> {
        let put_html = mock!(aws_sdk_s3::Client::put_object)
            .match_requests(|req| {
                req.bucket() == Some("example.com")
                    && req.key() == Some(SITE_INDEX)
                    && req.content_type() == Some("text/html")
                    && req.cache_control() == Some("public, max-age=0, s-maxage=86400")
            })
            .then_output(|| PutObjectOutput::builder().build());
        let s3_client = mock_client!(aws_sdk_s3, [&put_html]);
        let io = Io::new(
            "example.com".to_string(),
            "generator".to_string(),
            Some(s3_client),
        );

        io.write(SITE_INDEX, b"<html></html>".to_vec()).await?;

        assert_eq!(put_html.num_calls(), 1);
        Ok(())
    }

    // The template ships as a separate S3 object rather than being compiled in,
    // so nothing else in the build ever parses it. Uploading a broken one breaks
    // every site the generator renders.
    const EXAMPLE_LIST: &str = r#"
    {
        "title": "The List",
        "description": "A list of lists",
        "lists": [
            {
                "title": "Letters",
                "hidden": true,
                "list": ["A", "B", "C"]
            },
            {
                "title": "Numbers",
                "list": ["1", "2", {"item": "3", "tooltip": "three"}]
            }
        ],
        "footer": {
            "imports": ["<script src=\"https://example.com/kit.js\"></script>"],
            "links": [{"url": "https://example.com", "icon": "fa-solid fa-house", "title": "Home"}]
        }
    }
    "#;

    fn render_index_template(list_of_lists: &ListOfLists) -> String {
        let template = include_str!("../index.template");
        let env = build_environment(template).expect("index.template must compile");
        env.get_template(SITE_INDEX)
            .expect("compiled template must be registered")
            .render(context! { site_url => "example.com", ..Value::from(Serde(list_of_lists)) })
            .expect("index.template must render")
    }

    #[test]
    fn index_template_renders_the_site() {
        let list_of_lists: ListOfLists =
            serde_json::from_str(EXAMPLE_LIST).expect("example list must deserialize");

        let rendered = render_index_template(&list_of_lists);

        assert!(rendered.contains("<html"), "{rendered}");
        assert!(rendered.contains("The List"), "{rendered}");
        assert!(rendered.contains("A list of lists"), "{rendered}");
        assert!(rendered.contains("Numbers"), "{rendered}");
        assert!(
            rendered.contains("three"),
            "tooltip should render: {rendered}"
        );
        // The page's only <h1> is the site title; each visible list is an <h2> beneath it.
        assert_eq!(rendered.matches("<h1").count(), 1, "{rendered}");
        assert!(
            rendered.contains(r#"<h1 class="visually-hidden">The List</h1>"#),
            "{rendered}"
        );
        assert!(
            rendered.contains(r#"<h2 class="h3">Numbers</h2>"#),
            "{rendered}"
        );
        assert!(
            !rendered.contains("Letters"),
            "hidden list should not render: {rendered}"
        );
        assert!(
            rendered.contains(r#"<script defer src="https://example.com/kit.js"></script>"#),
            "footer import should render deferred: {rendered}"
        );
        assert!(
            rendered.contains(r#"<i class="fa-solid fa-house" aria-hidden="true"></i>"#),
            "footer link icon should render: {rendered}"
        );
    }

    #[test]
    fn index_template_inlines_known_footer_icons() {
        let list_of_lists: ListOfLists = serde_json::from_str(
            r#"{
                "title": "Icons",
                "lists": [{"title": "Only", "list": ["x"]}],
                "footer": {"links": [
                    {"url": "https://example.com/1", "icon": "fa-brands fa-github"},
                    {"url": "https://example.com/2", "icon": "fa-brands fa-letterboxd"},
                    {"url": "https://example.com/3", "icon": "\"><b>unknown"}
                ]}
            }"#,
        )
        .expect("list must deserialize");

        let rendered = render_index_template(&list_of_lists);

        assert_eq!(
            rendered.matches(r#"<svg class="footer-icon""#).count(),
            2,
            "{rendered}"
        );
        assert!(!rendered.contains("fa-brands"), "{rendered}");
        // Any other icon is left as a class for a footer import to draw.
        assert_eq!(rendered.matches("<i class=").count(), 1, "{rendered}");
        assert!(!rendered.contains("<b>unknown"), "{rendered}");

        // The icons' CC BY license requires the served page, which is minified, to credit them.
        let minified = String::from_utf8(minify_site(&rendered)).expect("page must be UTF-8");
        assert_eq!(
            minified
                .matches(
                    "<metadata>Font Awesome Free 7.3.1 by @fontawesome - https://fontawesome.com"
                )
                .count(),
            2,
            "{minified}"
        );
    }

    #[test]
    fn index_template_names_every_footer_link() {
        let list_of_lists: ListOfLists = serde_json::from_str(
            r#"{
                "title": "Links",
                "lists": [{"title": "Only", "list": ["x"]}],
                "footer": {"links": [
                    {"url": "https://example.com/1", "icon": "fa-brands fa-github", "title": "GitHub"},
                    {"url": "https://example.com/2", "icon": "fa-brands fa-github"}
                ]}
            }"#,
        )
        .expect("list must deserialize");

        let rendered = render_index_template(&list_of_lists);

        assert!(rendered.contains(r#" title="GitHub""#), "{rendered}");
        // minijinja escapes "/" in attribute values
        assert!(
            rendered.contains(r#" title="https:&#x2f;&#x2f;example.com&#x2f;2""#),
            "a link without a title should be named by its URL: {rendered}"
        );
    }

    #[test]
    fn index_template_tabs_do_not_toggle_the_menu() {
        let list_of_lists: ListOfLists =
            serde_json::from_str(EXAMPLE_LIST).expect("example list must deserialize");

        let rendered = render_index_template(&list_of_lists);

        // Only the hamburger button may toggle the menu: a toggle around the tabs also fires at
        // widths where the menu is always open.
        assert_eq!(
            rendered.matches(r#"data-bs-toggle="collapse""#).count(),
            1,
            "{rendered}"
        );
    }

    #[test]
    fn index_template_supports_color_modes() {
        let list_of_lists: ListOfLists =
            serde_json::from_str(EXAMPLE_LIST).expect("example list must deserialize");

        let rendered = render_index_template(&list_of_lists);

        for theme in ["light", "dark", "auto"] {
            let option = format!(r#"data-bs-theme-value="{theme}""#);
            assert_eq!(rendered.matches(&option).count(), 1, "{rendered}");
        }

        let set_theme = rendered
            .find("document.documentElement.setAttribute('data-bs-theme'")
            .expect("theme should be applied to the root element");
        let stylesheet = rendered
            .find(r#"<link rel="stylesheet""#)
            .expect("stylesheet should render");
        assert!(
            set_theme < stylesheet,
            "theme must be applied before first paint: {rendered}"
        );
    }

    #[test]
    fn index_template_renders_a_minimal_site() {
        // No description and no footer — every optional branch skipped.
        let list_of_lists: ListOfLists = serde_json::from_str(
            r#"{"title": "Bare", "lists": [{"title": "Only", "list": ["x"]}]}"#,
        )
        .expect("minimal list must deserialize");

        let rendered = render_index_template(&list_of_lists);

        assert!(rendered.contains("Bare"), "{rendered}");
        // description falls back to title for the meta tags
        assert!(
            rendered.contains(r#"name="description" content="Bare""#),
            "{rendered}"
        );
        assert!(
            !rendered.contains("<footer"),
            "footer should not render without a footer object: {rendered}"
        );
    }
}
