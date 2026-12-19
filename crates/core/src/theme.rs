use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rgb(pub u8, pub u8, pub u8);

#[derive(Debug, Clone, Serialize)]
pub struct DmsTheme {
    pub mode: String,
    pub source: String,
    pub bg: Rgb,
    pub surface_low: Rgb,
    pub surface: Rgb,
    pub surface_high: Rgb,
    pub fg: Rgb,
    pub fg_muted: Rgb,
    pub primary: Rgb,
    pub sel_bg: Rgb,
    pub sel_fg: Rgb,
    pub outline: Rgb,
    pub green: Rgb,
    pub yellow: Rgb,
    pub error: Rgb,
}

impl DmsTheme {
    pub fn fallback_dark() -> Self {
        Self {
            mode: "dark".into(),
            source: "Built-in dark".into(),
            bg: Rgb(0x15, 0x0b, 0x10),
            surface_low: Rgb(0x1c, 0x10, 0x17),
            surface: Rgb(0x22, 0x16, 0x1d),
            surface_high: Rgb(0x2a, 0x1c, 0x23),
            fg: Rgb(0xff, 0xef, 0xf5),
            fg_muted: Rgb(0xba, 0xa5, 0xaf),
            primary: Rgb(0xfb, 0xab, 0xdb),
            sel_bg: Rgb(0x63, 0x39, 0x53),
            sel_fg: Rgb(0xf9, 0xc0, 0xe0),
            outline: Rgb(0x52, 0x44, 0x4b),
            green: Rgb(0xa0, 0xfb, 0x7d),
            yellow: Rgb(0xff, 0xe0, 0x72),
            error: Rgb(0xff, 0x6e, 0x84),
        }
    }

    pub fn fallback_light() -> Self {
        Self {
            mode: "light".into(),
            source: "Built-in light".into(),
            bg: Rgb(0xff, 0xf7, 0xf9),
            surface_low: Rgb(0xfd, 0xf0, 0xf4),
            surface: Rgb(0xf7, 0xea, 0xee),
            surface_high: Rgb(0xf1, 0xe4, 0xe8),
            fg: Rgb(0x21, 0x19, 0x1d),
            fg_muted: Rgb(0x66, 0x5a, 0x60),
            primary: Rgb(0x8b, 0x3d, 0x6c),
            sel_bg: Rgb(0xf4, 0xd7, 0xe6),
            sel_fg: Rgb(0x3c, 0x1a, 0x2d),
            outline: Rgb(0xcc, 0xb8, 0xc1),
            green: Rgb(0x2e, 0x7d, 0x32),
            yellow: Rgb(0x9c, 0x65, 0x00),
            error: Rgb(0xba, 0x1a, 0x3a),
        }
    }

    pub fn load() -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let candidates = [
            home.join(".local/state/dms/dms-colors.json"),
            home.join(".cache/dms/dms-colors.json"),
        ];

        for path in candidates {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(root) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let mode = match root.get("mode").and_then(Value::as_str) {
                Some("light") => "light",
                _ => "dark",
            };
            let mut theme = if mode == "light" {
                Self::fallback_light()
            } else {
                Self::fallback_dark()
            };
            theme.mode = mode.to_string();
            theme.source = format!("DMS {mode}");

            if let Some(pal) = root.get("colors").and_then(|c| c.get(mode)) {
                apply_hex(pal, &["surface", "background"], &mut theme.bg);
                apply_hex(pal, &["surface_container_low"], &mut theme.surface_low);
                apply_hex(pal, &["surface_container"], &mut theme.surface);
                apply_hex(pal, &["surface_container_high"], &mut theme.surface_high);
                apply_hex(pal, &["on_surface"], &mut theme.fg);
                apply_hex(pal, &["on_surface_variant"], &mut theme.fg_muted);
                apply_hex(pal, &["primary"], &mut theme.primary);
                apply_hex(pal, &["secondary_container"], &mut theme.sel_bg);
                apply_hex(pal, &["on_secondary_container"], &mut theme.sel_fg);
                apply_hex(pal, &["outline_variant", "outline"], &mut theme.outline);
                apply_hex(pal, &["error"], &mut theme.error);
            }

            if let Some(dank16) = root.get("dank16") {
                if let Some(hex) = dank16
                    .get("color2")
                    .and_then(|c| c.get(mode).or_else(|| c.get("default")))
                    .and_then(Value::as_str)
                    .and_then(parse_hex)
                {
                    theme.green = hex;
                }
                if let Some(hex) = dank16
                    .get("color3")
                    .and_then(|c| c.get(mode).or_else(|| c.get("default")))
                    .and_then(Value::as_str)
                    .and_then(parse_hex)
                {
                    theme.yellow = hex;
                }
            }
            return theme;
        }

        Self::fallback_dark()
    }
}

fn apply_hex(obj: &Value, keys: &[&str], target: &mut Rgb) {
    for key in keys {
        if let Some(rgb) = obj.get(*key).and_then(Value::as_str).and_then(parse_hex) {
            *target = rgb;
            return;
        }
    }
}

pub fn parse_hex(s: &str) -> Option<Rgb> {
    let hex = s.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some(Rgb(r, g, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_hex() {
        assert_eq!(parse_hex("#fbabdb"), Some(Rgb(0xfb, 0xab, 0xdb)));
        assert_eq!(parse_hex("invalid"), None);
    }
}
