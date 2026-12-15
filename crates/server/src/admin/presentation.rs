//! Console templates, escaping, and display formatting.

use axum::http::StatusCode;
use axum::response::Response;

use super::console::{ConsoleError, ConsoleView};
use super::web_assets::WebAssets;
use crate::http::html_response;
use crate::state::AppState;

pub fn html_error(state: &AppState, status: StatusCode, message: String) -> Response {
    let template = load_template(state, "templates/partials/error.html")
        .unwrap_or_else(|_| "<div class=\"error-page\"><h2>Error {{status}}</h2><p>{{message}}</p></div>".to_string());
    let body = apply_template(template, &[("status", status.as_u16().to_string()), ("message", escape_html(&message))]);
    let mut response = render_admin_response(state, status, "Error", &body, PageLayout::centered());
    response.extensions_mut().insert(ConsoleError(message));
    response
}

pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }

    out
}

pub fn format_track_position(disc_no: Option<u16>, track_no: Option<u16>) -> String {
    match (disc_no, track_no) {
        (Some(d), Some(t)) => format!("{}.{:02}", d, t),
        (None, Some(t)) => format!("{:02}", t),
        _ => "-".to_string(),
    }
}

#[derive(Clone, Copy)]
pub struct PageLayout {
    pub nav: bool,
    pub centered: bool,
}

impl PageLayout {
    pub fn standard() -> Self {
        Self { nav: true, centered: false }
    }

    pub fn centered() -> Self {
        Self { nav: false, centered: true }
    }
}

pub fn render_admin_response(state: &AppState, status: StatusCode, title: &str, content: &str, layout: PageLayout) -> Response {
    let nav_template = if layout.nav && !layout.centered {
        load_template(state, "templates/partials/nav.html").unwrap_or_default()
    } else {
        String::new()
    };
    let footer_template = if layout.centered {
        load_template(state, "templates/partials/footer.html").unwrap_or_default()
    } else {
        String::new()
    };
    let view = build_page_view(title, content, layout, nav_template, &footer_template);
    let html = match load_template(state, "templates/layout.html") {
        Ok(template) => render_view_template(template, &view),
        Err(err) => format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\" /><title>{}</title></head><body>\
                <h1>Phonolite admin</h1><div>{}</div><pre>{}</pre></body></html>",
            escape_html(title),
            content,
            escape_html(&err)
        ),
    };
    let mut response = html_response(status, html);
    response.extensions_mut().insert(view);
    response
}

#[cfg(test)]
fn render_page_template(template: String, title: &str, content: &str, layout: PageLayout, nav_template: String, footer: &str) -> String {
    let view = build_page_view(title, content, layout, nav_template, footer);
    render_view_template(template, &view)
}

fn build_page_view(title: &str, content: &str, layout: PageLayout, nav_template: String, footer: &str) -> ConsoleView {
    let page = title.to_ascii_lowercase();
    let current = |name: &str| {
        if page == name {
            "aria-current=\"page\"".to_string()
        } else {
            String::new()
        }
    };
    let nav = if layout.nav && !layout.centered {
        apply_template(
            nav_template,
            &[
                ("nav_class", String::new()),
                ("nav_library_current", current("library")),
                ("nav_users_current", current("users")),
                ("nav_logs_current", current("logs")),
                ("nav_performance_current", current("performance")),
                ("nav_settings_current", current("settings")),
                ("server_version", escape_html(env!("CARGO_PKG_VERSION"))),
            ],
        )
    } else {
        String::new()
    };

    ConsoleView {
        title: title.to_string(),
        page,
        page_class: if layout.centered { "centered" } else { "" }.to_string(),
        nav,
        footer: if layout.centered { footer.to_string() } else { String::new() },
        content: content.to_string(),
        assets: super::web_assets::asset_version().to_string(),
    }
}

fn render_view_template(template: String, view: &ConsoleView) -> String {
    apply_template(
        template,
        &[
            ("title", escape_html(&view.title)),
            ("page", escape_html(&view.page)),
            ("page_class", escape_html(&view.page_class)),
            ("nav", view.nav.clone()),
            ("footer", view.footer.clone()),
            ("content", view.content.clone()),
            ("assets", escape_html(&view.assets)),
        ],
    )
}

pub fn apply_template(mut template: String, replacements: &[(&str, String)]) -> String {
    for (key, value) in replacements {
        let token = format!("{{{{{}}}}}", key);
        template = template.replace(&token, value);
    }

    template
}

pub fn load_template(_state: &AppState, name: &str) -> Result<String, String> {
    let assets = WebAssets::configured();
    let template = assets.get(name).ok_or_else(|| format!("template not found: {name}"))?.text()?;
    insert_icons(template, |icon| icon_svg(&assets, icon))
}

fn icon_svg(assets: &WebAssets, icon: &str) -> Result<String, String> {
    let file = format!("static/icons/{icon}.svg");
    assets.get(&file).ok_or_else(|| format!("icon not found: {file}"))?.text()
}

#[cfg(test)]
pub(crate) fn with_icons(template: &str) -> String {
    let assets = WebAssets::default();
    insert_icons(template.to_string(), |icon| icon_svg(&assets, icon)).unwrap()
}

const ICON_PLACEHOLDER: &str = "{{icon:";

// Templates share the app's vendored SVGs, e.g. `{{icon:lucide/x}}`, before page values are filled in.
fn insert_icons(template: String, mut icon: impl FnMut(&str) -> Result<String, String>) -> Result<String, String> {
    if !template.contains(ICON_PLACEHOLDER) {
        return Ok(template);
    }

    let mut out = String::with_capacity(template.len());
    let mut rest = template.as_str();
    while let Some(start) = rest.find(ICON_PLACEHOLDER) {
        out.push_str(&rest[..start]);
        let name_and_rest = &rest[start + ICON_PLACEHOLDER.len()..];
        let end = name_and_rest.find("}}").ok_or("unclosed icon placeholder")?;
        out.push_str(icon(&name_and_rest[..end])?.trim_end());
        rest = &name_and_rest[end + 2..];
    }

    out.push_str(rest);
    Ok(out)
}

pub fn url_escape(input: &str) -> String {
    let mut out = String::new();
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }

    out
}

pub fn format_duration_ms(duration_ms: u32) -> String {
    if duration_ms == 0 {
        return "-".to_string();
    }

    let total_secs = duration_ms / 1000;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    if hours > 0 {
        format!("{}:{:02}:{:02}", hours, minutes, seconds)
    } else {
        format!("{}:{:02}", minutes, seconds)
    }
}

pub fn truncate_text(value: &str, max: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in value.chars() {
        if count >= max {
            out.push_str("...");
            return out;
        }

        out.push(ch);
        count += 1;
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{render_page_template, PageLayout};

    #[test]
    fn rendering_preserves_escaping_and_unicode_boundaries() {
        assert_eq!(super::escape_html("<&>\"'é"), "&lt;&amp;&gt;&quot;&#39;é");
        assert_eq!(super::url_escape("A é/&"), "A%20%C3%A9%2F%26");
        assert_eq!(super::truncate_text("é中ab", 2), "é中...");
        assert_eq!(super::format_duration_ms(3_661_000), "1:01:01");
        assert_eq!(super::format_track_position(Some(2), Some(3)), "2.03");
    }

    fn render_page(title: &str, layout: PageLayout) -> String {
        render_page_template(
            include_str!("../../../../web/templates/layout.html").to_string(),
            title,
            "<article>Page content</article>",
            layout,
            super::with_icons(include_str!("../../../../web/templates/partials/nav.html")),
            include_str!("../../../../web/templates/partials/footer.html"),
        )
    }

    #[test]
    fn console_shell_marks_only_the_current_page() {
        for title in ["Library", "Users", "Logs", "Performance", "Settings"] {
            let html = render_page(title, PageLayout::standard());
            let page = title.to_ascii_lowercase();
            assert!(html.contains(&format!("data-page=\"{page}\"")));
            assert_eq!(html.matches("aria-current=\"page\"").count(), 1);
            let current_link = html
                .split("<a ")
                .filter_map(|link| link.split_once('>'))
                .map(|(attributes, _)| attributes)
                .find(|attributes| attributes.contains("aria-current=\"page\""))
                .expect("active navigation link");
            assert!(current_link.contains(&format!("href=\"/{page}\"")));
            assert!(html.contains("<article>Page content</article>"));
            assert!(!html.contains("console-loading"));
            assert!(!html.contains("{{"), "unresolved template token on {title}");
        }
    }

    #[test]
    fn pages_name_the_build_of_their_styles_and_scripts() {
        let version = super::super::web_assets::asset_version();
        assert_eq!(version.len(), 16);
        let html = render_page("Settings", PageLayout::standard());
        assert!(html.contains(&format!("data-console-assets=\"{version}\"")));
        assert!(html.contains(&format!("/assets/css/admin.css?v={version}")));
        assert!(html.contains(&format!("/assets/js/app.js?v={version}")));
    }

    #[test]
    fn centered_pages_omit_private_navigation() {
        for title in ["Login", "Setup", "Error"] {
            let html = render_page(title, PageLayout::centered());
            assert!(html.contains("centered"));
            assert!(!html.contains("action=\"/logout\""));
            assert!(!html.contains("href=\"/settings\""));
            assert!(!html.contains("data-action=\"restart\""));
            assert!(!html.contains("data-action=\"shutdown\""));
            assert!(!html.contains("{{"));
        }
    }

    #[test]
    fn templates_name_icons_from_the_vendored_set() {
        let html = super::insert_icons("<a>{{icon:lucide/x}}{{label}}{{icon:tabler/edit}}</a>".to_string(), |name| {
            Ok(format!("<svg data-icon=\"{name}\"></svg>\n"))
        })
        .unwrap();
        assert_eq!(
            html,
            "<a><svg data-icon=\"lucide/x\"></svg>{{label}}<svg data-icon=\"tabler/edit\"></svg></a>"
        );
        assert!(super::insert_icons("{{icon:lucide/x".to_string(), |_| Ok(String::new())).is_err());

        let assets = super::WebAssets::default();
        for name in super::super::web_assets::embedded_names().filter(|name| name.starts_with("templates/")) {
            let html = super::with_icons(&assets.get(name).unwrap().text().unwrap());
            assert!(!html.contains(super::ICON_PLACEHOLDER), "{name}");
        }

        for name in super::super::web_assets::embedded_names().filter(|name| name.starts_with("static/icons/") && name.ends_with(".svg")) {
            let svg = assets.get(name).unwrap().text().unwrap();
            for attribute in [
                r#"aria-hidden="true""#,
                r#"focusable="false""#,
                r#"stroke-width="2""#,
                r#"viewBox="0 0 24 24""#,
            ] {
                assert!(svg.contains(attribute), "{name} lacks {attribute}");
            }
        }
    }

    #[test]
    fn shell_escapes_title_and_page_attributes() {
        let html = render_page("<Error>\"", PageLayout::centered());
        assert!(html.contains("&lt;Error&gt;&quot;"));
        assert!(html.contains("data-page=\"&lt;error&gt;&quot;\""));
        assert!(!html.contains("<Error>"));
    }

    #[test]
    fn console_view_metadata_stays_separate_from_page_markup() {
        let view = super::build_page_view(
            "Settings",
            "<article data-page=\"login\">{{page}} {{title}}</article>",
            PageLayout::standard(),
            include_str!("../../../../web/templates/partials/nav.html").to_string(),
            "<footer>Phonolite</footer>",
        );
        let json = serde_json::to_value(view).unwrap();
        assert_eq!(json["title"], "Settings");
        assert_eq!(json["page"], "settings");
        assert_eq!(json["page_class"], "");
        assert!(json["content"].as_str().unwrap().contains("{{page}}"));
        assert_eq!(json["nav"].as_str().unwrap().matches("aria-current=\"page\"").count(), 1);

        let view = super::build_page_view("Login", "form", PageLayout::centered(), "private nav".to_string(), "footer");
        assert_eq!(view.page_class, "centered");
        assert!(view.nav.is_empty());
    }
}
