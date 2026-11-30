use cef::{CefString, CommandLine, ImplCommandLine};
use std::{
    collections::{BTreeMap, HashSet},
    fs, mem,
    path::{Component, Path, PathBuf},
    process::Command,
    ptr,
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use windows_sys::Win32::{Security::Cryptography::*, System::Threading::CREATE_NO_WINDOW};

const MAX_CRX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 128;
static RESTART_REQUESTED: AtomicBool = AtomicBool::new(false);
static INSTALL_LOCK: Mutex<()> = Mutex::new(());
static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);
static PENDING_REMOVALS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct StagingDirGuard(PathBuf);

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

type JsonObject = BTreeMap<String, JsonValue>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum JsonValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(JsonObject),
}

impl JsonValue {
    fn into_object(self) -> Option<JsonObject> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    fn as_object(&self) -> Option<&JsonObject> {
        match self {
            Self::Object(map) => Some(map),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value.as_str()),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(raw) => raw.parse::<i64>().ok(),
            _ => None,
        }
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> JsonParser<'a> {
    fn new(text: &'a str) -> Self {
        let text = text.trim_start_matches('\u{FEFF}');
        Self {
            bytes: text.as_bytes(),
            position: 0,
        }
    }

    fn skip_whitespace(&mut self) {
        while self
            .bytes
            .get(self.position)
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
        {
            self.position += 1;
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_whitespace();
        self.bytes.get(self.position).copied()
    }

    fn consume(&mut self, expected: u8) -> bool {
        if self.peek() == Some(expected) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, expected: u8) -> Result<(), String> {
        if self.consume(expected) {
            Ok(())
        } else {
            Err(format!("Ожидался символ '{}' в JSON.", expected as char))
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("Превышена глубина вложенности JSON.".to_owned());
        }
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1).map(JsonValue::Object),
            Some(b'[') => self.parse_array(depth + 1).map(JsonValue::Array),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => {
                self.expect_literal(b"true")?;
                Ok(JsonValue::Bool(true))
            }
            Some(b'f') => {
                self.expect_literal(b"false")?;
                Ok(JsonValue::Bool(false))
            }
            Some(b'n') => {
                self.expect_literal(b"null")?;
                Ok(JsonValue::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number().map(JsonValue::Number),
            _ => Err("Неожиданный токен в JSON.".to_owned()),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonObject, String> {
        self.expect(b'{')?;
        let mut map = BTreeMap::new();
        if self.consume(b'}') {
            return Ok(map);
        }
        loop {
            let key = self.parse_string()?;
            self.expect(b':')?;
            let value = self.parse_value(depth)?;
            map.insert(key, value);
            if self.consume(b'}') {
                return Ok(map);
            }
            self.expect(b',')?;
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Vec<JsonValue>, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        if self.consume(b']') {
            return Ok(items);
        }
        loop {
            items.push(self.parse_value(depth)?);
            if self.consume(b']') {
                return Ok(items);
            }
            self.expect(b',')?;
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut result = String::new();
        while let Some(byte) = self.bytes.get(self.position).copied() {
            self.position += 1;
            match byte {
                b'"' => return Ok(result),
                b'\\' => {
                    let escaped = self
                        .bytes
                        .get(self.position)
                        .copied()
                        .ok_or_else(|| "Незавершённая escape-последовательность JSON.".to_owned())?;
                    self.position += 1;
                    match escaped {
                        b'"' => result.push('"'),
                        b'\\' => result.push('\\'),
                        b'/' => result.push('/'),
                        b'b' => result.push('\u{0008}'),
                        b'f' => result.push('\u{000C}'),
                        b'n' => result.push('\n'),
                        b'r' => result.push('\r'),
                        b't' => result.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                if self.bytes.get(self.position..self.position + 2) != Some(b"\\u")
                                {
                                    return Err("Некорректная суррогатная пара в JSON.".to_owned());
                                }
                                self.position += 2;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err("Некорректная суррогатная пара в JSON.".to_owned());
                                }
                                let scalar = 0x10000
                                    + ((u32::from(code) - 0xD800) << 10)
                                    + (u32::from(low) - 0xDC00);
                                let character = char::from_u32(scalar)
                                    .ok_or_else(|| "Некорректный Unicode в JSON.".to_owned())?;
                                result.push(character);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err("Изолированный суррогат в JSON.".to_owned());
                            } else {
                                let character = char::from_u32(u32::from(code))
                                    .ok_or_else(|| "Некорректный Unicode в JSON.".to_owned())?;
                                result.push(character);
                            }
                        }
                        _ => return Err("Неизвестная escape-последовательность JSON.".to_owned()),
                    }
                }
                0x00..=0x1F => return Err("Управляющий символ в строке JSON.".to_owned()),
                _ => {
                    let start = self.position - 1;
                    let width = match byte {
                        0x20..=0x7F => 1,
                        0xC2..=0xDF => 2,
                        0xE0..=0xEF => 3,
                        0xF0..=0xF4 => 4,
                        _ => return Err("Некорректный UTF-8 в JSON.".to_owned()),
                    };
                    let end = start + width;
                    let slice = self
                        .bytes
                        .get(start..end)
                        .ok_or_else(|| "Некорректный UTF-8 в JSON.".to_owned())?;
                    let text = std::str::from_utf8(slice)
                        .map_err(|_| "Некорректный UTF-8 в JSON.".to_owned())?;
                    result.push_str(text);
                    self.position = end;
                }
            }
        }
        Err("Незавершённая строка JSON.".to_owned())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        let digits = self
            .bytes
            .get(self.position..self.position + 4)
            .ok_or_else(|| "Некорректный Unicode escape в JSON.".to_owned())?;
        let digits = std::str::from_utf8(digits)
            .map_err(|_| "Некорректный Unicode escape в JSON.".to_owned())?;
        let value = u16::from_str_radix(digits, 16)
            .map_err(|_| "Некорректный Unicode escape в JSON.".to_owned())?;
        self.position += 4;
        Ok(value)
    }

    fn parse_number(&mut self) -> Result<String, String> {
        self.skip_whitespace();
        let start = self.position;
        if self.bytes.get(self.position) == Some(&b'-') {
            self.position += 1;
        }
        match self.bytes.get(self.position) {
            Some(b'0') => self.position += 1,
            Some(b'1'..=b'9') => {
                self.position += 1;
                while self
                    .bytes
                    .get(self.position)
                    .is_some_and(u8::is_ascii_digit)
                {
                    self.position += 1;
                }
            }
            _ => return Err("Некорректное число в JSON.".to_owned()),
        }
        if self.bytes.get(self.position) == Some(&b'.') {
            self.position += 1;
            if !self
                .bytes
                .get(self.position)
                .is_some_and(u8::is_ascii_digit)
            {
                return Err("Некорректная дробная часть числа в JSON.".to_owned());
            }
            while self
                .bytes
                .get(self.position)
                .is_some_and(u8::is_ascii_digit)
            {
                self.position += 1;
            }
        }
        if matches!(self.bytes.get(self.position), Some(b'e' | b'E')) {
            self.position += 1;
            if matches!(self.bytes.get(self.position), Some(b'+' | b'-')) {
                self.position += 1;
            }
            if !self
                .bytes
                .get(self.position)
                .is_some_and(u8::is_ascii_digit)
            {
                return Err("Некорректный порядок числа в JSON.".to_owned());
            }
            while self
                .bytes
                .get(self.position)
                .is_some_and(u8::is_ascii_digit)
            {
                self.position += 1;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.position])
            .map(str::to_owned)
            .map_err(|_| "Некорректное число в JSON.".to_owned())
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), String> {
        self.skip_whitespace();
        if self.bytes.get(self.position..self.position + literal.len()) == Some(literal) {
            self.position += literal.len();
            Ok(())
        } else {
            Err("Некорректный литерал в JSON.".to_owned())
        }
    }

    fn finish(&mut self) -> Result<(), String> {
        self.skip_whitespace();
        if self.position == self.bytes.len() {
            Ok(())
        } else {
            Err("Лишние данные после JSON.".to_owned())
        }
    }
}

fn parse_json_str(text: &str) -> Result<JsonValue, String> {
    let mut parser = JsonParser::new(text);
    let value = parser.parse_value(0)?;
    parser.finish()?;
    Ok(value)
}

fn write_json_pretty(value: &JsonValue) -> String {
    let mut output = String::new();
    format_json_value(value, 0, &mut output);
    output
}

fn format_json_value(value: &JsonValue, indent: usize, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        JsonValue::Number(raw) => out.push_str(raw),
        JsonValue::String(text) => format_json_string(text, out),
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push_str("[\n");
            let next = indent + 2;
            for (index, item) in items.iter().enumerate() {
                push_indent(out, next);
                format_json_value(item, next, out);
                if index + 1 < items.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, indent);
            out.push(']');
        }
        JsonValue::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push_str("{\n");
            let next = indent + 2;
            for (index, (key, value)) in map.iter().enumerate() {
                push_indent(out, next);
                format_json_string(key, out);
                out.push_str(": ");
                format_json_value(value, next, out);
                if index + 1 < map.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            push_indent(out, indent);
            out.push('}');
        }
    }
}

fn push_indent(out: &mut String, spaces: usize) {
    for _ in 0..spaces {
        out.push(' ');
    }
}

fn format_json_string(value: &str, out: &mut String) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        output.push(char::from(TABLE[((triple >> 18) & 0x3F) as usize]));
        output.push(char::from(TABLE[((triple >> 12) & 0x3F) as usize]));
        if chunk.len() > 1 {
            output.push(char::from(TABLE[((triple >> 6) & 0x3F) as usize]));
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(char::from(TABLE[(triple & 0x3F) as usize]));
        } else {
            output.push('=');
        }
    }
    output
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionInfo {
    pub id: String,
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub pinned: bool,
    pub popup_url: Option<String>,
    pub options_url: Option<String>,
    pub icon_path: Option<PathBuf>,
}

fn extension_roots(data_dir: &Path) -> (PathBuf, PathBuf) {
    (
        data_dir.join("Extensions"),
        data_dir.join("CEF").join("Default").join("Extensions"),
    )
}

fn pending_removals_snapshot() -> HashSet<String> {
    PENDING_REMOVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

fn exact_extension_id(name: &str) -> Option<String> {
    (name.len() == 32)
        .then(|| extension_id(name))
        .flatten()
}

fn parse_version_segments(name: &str) -> Option<Vec<u64>> {
    if name.is_empty() {
        return None;
    }
    let mut segments = Vec::new();
    for part in name.split(['.', '_']) {
        if part.is_empty() {
            return None;
        }
        segments.push(part.parse::<u64>().ok()?);
    }
    (!segments.is_empty()).then_some(segments)
}

fn latest_version_dir(ext_root: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(ext_root).ok()?;
    let mut candidates = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() || !path.join("manifest.json").is_file() {
                return None;
            }
            let name = entry.file_name().to_str()?.to_owned();
            let segments = parse_version_segments(&name)?;
            Some((segments, name, path))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    candidates.pop().map(|(_, _, path)| path)
}

fn component_extension_ids(preferences_path: &Path) -> HashSet<String> {
    let Some(preferences) = read_json(preferences_path) else {
        return HashSet::new();
    };
    let Some(settings) = preferences
        .get("extensions")
        .and_then(JsonValue::as_object)
        .and_then(|extensions| extensions.get("settings"))
        .and_then(JsonValue::as_object)
    else {
        return HashSet::new();
    };
    settings
        .iter()
        .filter_map(|(id, entry)| {
            let location = entry
                .as_object()?
                .get("location")
                .and_then(JsonValue::as_i64)?;
            matches!(location, 5 | 10).then(|| id.to_ascii_lowercase())
        })
        .collect()
}

fn scan_extensions_in(
    managed_root: &Path,
    profile_root: Option<&Path>,
    pinned: &HashSet<String>,
    pending_removals: &HashSet<String>,
) -> Vec<ExtensionInfo> {
    let mut extensions = Vec::new();
    let mut seen = HashSet::new();

    if let Ok(entries) = fs::read_dir(managed_root) {
        for entry in entries.filter_map(Result::ok) {
            let Some(id) = entry.file_name().to_str().and_then(exact_extension_id) else {
                continue;
            };
            if pending_removals.contains(&id) || seen.contains(&id) {
                continue;
            }
            if let Some(info) = read_extension(&entry.path(), &id, pinned.contains(&id)) {
                seen.insert(id);
                extensions.push(info);
            }
        }
    }

    if let Some(profile_root) = profile_root
        && let Ok(entries) = fs::read_dir(profile_root)
    {
        let component_ids = profile_root
            .parent()
            .map(|dir| component_extension_ids(&dir.join("Preferences")))
            .unwrap_or_default();
        for entry in entries.filter_map(Result::ok) {
            let Some(id) = entry.file_name().to_str().and_then(exact_extension_id) else {
                continue;
            };
            if pending_removals.contains(&id)
                || component_ids.contains(&id)
                || seen.contains(&id)
            {
                continue;
            }
            let Some(version_dir) = latest_version_dir(&entry.path()) else {
                continue;
            };
            if let Some(info) = read_extension(&version_dir, &id, pinned.contains(&id)) {
                seen.insert(id);
                extensions.push(info);
            }
        }
    }

    extensions.sort_by(|left, right| {
        left.name
            .to_lowercase()
            .cmp(&right.name.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    extensions
}

pub fn installed_extensions() -> Vec<ExtensionInfo> {
    let Some(data_dir) = crate::storage::data_dir() else {
        return Vec::new();
    };
    let (managed_root, profile_root) = extension_roots(&data_dir);
    let pinned = read_pinned(&managed_root);
    let pending_removals = pending_removals_snapshot();
    scan_extensions_in(&managed_root, Some(&profile_root), &pinned, &pending_removals)
}

fn extension_exists_in(
    managed_root: &Path,
    profile_root: Option<&Path>,
    id: &str,
) -> bool {
    managed_root.join(id).join("manifest.json").is_file()
        || profile_root.is_some_and(|root| latest_version_dir(&root.join(id)).is_some())
}

fn write_pinned(root: &Path, ids: &HashSet<String>) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|error| error.to_string())?;
    let mut sorted = ids.iter().cloned().collect::<Vec<_>>();
    sorted.sort();
    let contents = if sorted.is_empty() {
        String::new()
    } else {
        format!("{}\n", sorted.join("\n"))
    };
    fs::write(root.join("pinned.txt"), contents)
        .map_err(|error| format!("Не удалось сохранить закрепления расширений: {error}"))
}

fn set_pinned_in(
    managed_root: &Path,
    profile_root: Option<&Path>,
    pending_removals: &HashSet<String>,
    id: &str,
    pinned: bool,
) -> Result<(), String> {
    let Some(id) = exact_extension_id(id) else {
        return Err("Расширение не установлено.".to_owned());
    };
    if pending_removals.contains(&id) || !extension_exists_in(managed_root, profile_root, &id) {
        return Err("Расширение не установлено.".to_owned());
    }
    let mut ids = read_pinned(managed_root);
    if pinned {
        ids.insert(id);
    } else {
        ids.remove(&id);
    }
    write_pinned(managed_root, &ids)
}

pub fn set_pinned(id: &str, pinned: bool) -> Result<(), String> {
    let data_dir =
        crate::storage::data_dir().ok_or_else(|| "Каталог данных недоступен.".to_owned())?;
    let (managed_root, profile_root) = extension_roots(&data_dir);
    let pending = pending_removals_snapshot();
    set_pinned_in(&managed_root, Some(&profile_root), &pending, id, pinned)
}

fn uninstall_extension_in(
    managed_root: &Path,
    profile_root: Option<&Path>,
    id: &str,
    pending_removals: &mut HashSet<String>,
) -> Result<bool, String> {
    let Some(id) = exact_extension_id(id) else {
        return Err("Некорректный идентификатор расширения.".to_owned());
    };
    let managed_dir = managed_root.join(&id);
    let profile_dir = profile_root.map(|root| root.join(&id));
    if !managed_dir.exists() && !profile_dir.as_ref().is_some_and(|dir| dir.exists()) {
        return Err("Расширение не найдено.".to_owned());
    }
    let pinned_path = managed_root.join("pinned.txt");
    if pinned_path.is_file() {
        let mut ids = read_pinned(managed_root);
        if ids.remove(&id) {
            write_pinned(managed_root, &ids)?;
        }
    }
    if managed_dir.exists() {
        let _ = fs::remove_dir_all(&managed_dir);
    }
    pending_removals.insert(id);
    Ok(true)
}

pub fn uninstall_extension(id: &str) -> Result<bool, String> {
    let data_dir =
        crate::storage::data_dir().ok_or_else(|| "Каталог данных недоступен.".to_owned())?;
    let (managed_root, profile_root) = extension_roots(&data_dir);
    let mut pending = PENDING_REMOVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    uninstall_extension_in(&managed_root, Some(&profile_root), id, &mut pending)
}

fn apply_pending_removals_in(
    managed_root: &Path,
    profile_root: Option<&Path>,
    pending_removals: &mut HashSet<String>,
) {
    let ids = std::mem::take(pending_removals);
    for id in ids {
        let managed_dir = managed_root.join(&id);
        if managed_dir.exists() {
            let _ = fs::remove_dir_all(&managed_dir);
        }
        if let Some(profile_root) = profile_root {
            let profile_dir = profile_root.join(&id);
            if profile_dir.exists() {
                let _ = fs::remove_dir_all(&profile_dir);
            }
        }
    }
}

pub fn apply_pending_removals() {
    let Some(data_dir) = crate::storage::data_dir() else {
        return;
    };
    let (managed_root, profile_root) = extension_roots(&data_dir);
    let mut pending = PENDING_REMOVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    apply_pending_removals_in(&managed_root, Some(&profile_root), &mut pending);
}

fn read_pinned(root: &Path) -> HashSet<String> {
    fs::read_to_string(root.join("pinned.txt"))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter_map(exact_extension_id)
        .collect()
}

fn read_extension(root: &Path, id: &str, pinned: bool) -> Option<ExtensionInfo> {
    let manifest = read_json(&root.join("manifest.json"))?;
    let name = localized_name(root, &manifest);
    let version = non_empty_string(&manifest, "version");
    let description = localized_manifest_text(root, &manifest, "description");
    let action = manifest
        .get("action")
        .and_then(JsonValue::as_object)
        .or_else(|| manifest.get("browser_action").and_then(JsonValue::as_object));
    let popup = action
        .and_then(|action| non_empty_string(action, "default_popup"))
        .and_then(|path| extension_url(id, &path));
    let options = non_empty_string(&manifest, "options_page")
        .or_else(|| {
            manifest
                .get("options_ui")
                .and_then(JsonValue::as_object)
                .and_then(|options| non_empty_string(options, "page"))
        })
        .and_then(|path| extension_url(id, &path));
    let icon = action
        .and_then(|action| {
            non_empty_string(action, "default_icon").or_else(|| {
                action
                    .get("default_icon")
                    .and_then(JsonValue::as_object)
                    .and_then(select_icon)
            })
        })
        .or_else(|| {
            manifest
                .get("icons")
                .and_then(JsonValue::as_object)
                .and_then(select_icon)
        })
        .and_then(|path| safe_resource_path(root, &path));
    Some(ExtensionInfo {
        id: id.to_owned(),
        name,
        version,
        description,
        pinned,
        popup_url: popup,
        options_url: options,
        icon_path: icon,
    })
}

fn read_json(path: &Path) -> Option<JsonObject> {
    let text = fs::read_to_string(path).ok()?;
    parse_json_str(&text).ok()?.into_object()
}

fn non_empty_string(dictionary: &JsonObject, key: &str) -> Option<String> {
    let value = dictionary.get(key)?.as_str()?;
    (!value.trim().is_empty()).then(|| value.to_owned())
}

fn is_valid_extension_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let Some(manifest) = read_json(&path.join("manifest.json")) else {
        return false;
    };
    let valid_version = manifest
        .get("manifest_version")
        .and_then(JsonValue::as_i64)
        .is_some_and(|version| matches!(version, 2 | 3));
    valid_version && non_empty_string(&manifest, "name").is_some()
}

fn localized_manifest_text(root: &Path, manifest: &JsonObject, key: &str) -> Option<String> {
    let raw = non_empty_string(manifest, key)?;
    let default_locale = non_empty_string(manifest, "default_locale");
    let current_locale = crate::storage::load_preferences().language.as_str();
    localized_manifest_text_with(
        &raw,
        default_locale.as_deref(),
        current_locale,
        |locale, message_key| {
            let path = safe_resource_path(root, &format!("_locales/{locale}/messages.json"))?;
            localized_message(&path, message_key)
        },
    )
}

fn localized_name(root: &Path, manifest: &JsonObject) -> String {
    let short_name = non_empty_string(manifest, "short_name");
    let name = non_empty_string(manifest, "name")
        .or_else(|| short_name.clone())
        .unwrap_or_else(|| "Расширение".to_owned());
    let default_locale = non_empty_string(manifest, "default_locale");
    let current_locale = crate::storage::load_preferences().language.as_str();
    localized_name_with(
        &name,
        default_locale.as_deref(),
        current_locale,
        short_name.as_deref(),
        |locale, key| {
            let path = safe_resource_path(root, &format!("_locales/{locale}/messages.json"))?;
            localized_message(&path, key)
        },
    )
}

fn localized_message(path: &Path, key: &str) -> Option<String> {
    let messages = read_json(path)?;
    read_nested_message(
        &messages,
        |messages| messages.get(key).and_then(JsonValue::as_object),
        |message| non_empty_string(message, "message"),
    )
}

fn read_nested_message<'a, P, C>(
    parent: &'a P,
    read_entry: impl FnOnce(&'a P) -> Option<C>,
    read_message: impl FnOnce(&C) -> Option<String>,
) -> Option<String> {
    let entry = read_entry(parent)?;
    read_message(&entry)
}

fn localized_manifest_text_with(
    raw: &str,
    default_locale: Option<&str>,
    current_locale: &str,
    mut read_message: impl FnMut(&str, &str) -> Option<String>,
) -> Option<String> {
    if let Some(key) = raw
        .strip_prefix("__MSG_")
        .and_then(|value| value.strip_suffix("__"))
    {
        for locale in locale_candidates(current_locale, default_locale) {
            if let Some(localized) = read_message(&locale, key)
                && !localized.trim().is_empty()
            {
                return Some(localized);
            }
        }
        None
    } else {
        (!raw.trim().is_empty()).then(|| raw.to_owned())
    }
}

fn localized_name_with(
    name: &str,
    default_locale: Option<&str>,
    current_locale: &str,
    short_name: Option<&str>,
    read_message: impl FnMut(&str, &str) -> Option<String>,
) -> String {
    if let Some(localized) =
        localized_manifest_text_with(name, default_locale, current_locale, read_message)
    {
        return localized;
    }
    short_name
        .filter(|name| {
            !name.trim().is_empty() && !(name.starts_with("__MSG_") && name.ends_with("__"))
        })
        .unwrap_or("Расширение")
        .to_owned()
}

fn locale_candidates(current_locale: &str, default_locale: Option<&str>) -> Vec<String> {
    let mut candidates = Vec::new();
    for locale in [Some(current_locale), default_locale].into_iter().flatten() {
        let locale = locale.trim().replace('-', "_");
        if locale.is_empty()
            || !locale
                .bytes()
                .all(|character| character.is_ascii_alphanumeric() || character == b'_')
        {
            continue;
        }
        let language = locale.split_once('_').map(|(language, _)| language);
        for candidate in [Some(locale.as_str()), language].into_iter().flatten() {
            if !candidate.is_empty()
                && !candidates
                    .iter()
                    .any(|existing: &String| existing.eq_ignore_ascii_case(candidate))
            {
                candidates.push(candidate.to_owned());
            }
        }
    }
    candidates
}

fn select_icon(icons: &JsonObject) -> Option<String> {
    ["32", "24", "19", "16", "48", "128"]
        .iter()
        .find_map(|size| non_empty_string(icons, size))
}

fn extension_url(id: &str, path: &str) -> Option<String> {
    let path = path.strip_prefix('/').unwrap_or(path);
    let candidate = Path::new(path);
    if path.is_empty()
        || path.contains([':', '\\'])
        || candidate
            .components()
            .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    Some(format!("chrome-extension://{id}/{path}"))
}

fn safe_resource_path(root: &Path, path: &str) -> Option<PathBuf> {
    let relative = Path::new(path);
    if relative
        .components()
        .any(|component| !matches!(component, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let path = root.join(relative);
    path.is_file().then_some(path)
}

pub fn configure_command_line(command_line: &CommandLine) {
    let switch = CefString::from("load-extension");
    if command_line.has_switch(Some(&switch)) != 0 {
        return;
    }
    let Some(root) = crate::storage::data_dir().map(|path| path.join("Extensions")) else {
        return;
    };
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let pending = pending_removals_snapshot();
    let mut paths = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(exact_extension_id)
                .is_some_and(|id| !pending.contains(&id))
        })
        .map(|entry| entry.path())
        .filter(|path| is_valid_extension_dir(path))
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    paths.sort();
    if !paths.is_empty() {
        command_line.append_switch_with_value(
            Some(&switch),
            Some(&CefString::from(paths.join(",").as_str())),
        );
    }
}

pub fn is_web_store_download(url: &str, name: &str) -> bool {
    if !name.to_ascii_lowercase().ends_with(".crx") {
        return false;
    }
    url::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && matches!(
                url.host_str(),
                Some("clients2.google.com" | "clients2.googleusercontent.com")
            )
    })
}

pub fn install_crx(path: &Path, suggested_name: &str) -> Result<String, String> {
    let _install_guard = INSTALL_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let expected_id = extension_id(suggested_name).or_else(|| {
        path.file_name()
            .and_then(|name| name.to_str())
            .and_then(extension_id)
    });
    let bytes = fs::read(path).map_err(|error| format!("Не удалось прочитать CRX: {error}"))?;
    if bytes.len() as u64 > MAX_CRX_BYTES {
        return Err("Пакет расширения больше 256 МБ.".to_owned());
    }
    let zip_offset = crx_zip_offset(&bytes)?;
    let (id, public_key) = crx_identity(&bytes, expected_id.as_deref())?;
    let root = crate::storage::data_dir()
        .ok_or_else(|| "Каталог данных недоступен.".to_owned())?
        .join("Extensions");
    let staging = root.join(format!(
        ".installing-{id}-{}",
        STAGING_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    if staging.exists() {
        fs::remove_dir_all(&staging).map_err(|error| error.to_string())?;
    }
    fs::create_dir_all(&staging).map_err(|error| error.to_string())?;
    let _staging_guard = StagingDirGuard(staging.clone());
    let package = staging.join("package.zip");
    fs::write(&package, &bytes[zip_offset..])
        .map_err(|error| format!("Не удалось распаковать CRX: {error}"))?;
    validate_archive(&package)?;
    extract_archive(&package, &staging)?;
    fs::remove_file(&package).ok();
    let manifest = staging.join("manifest.json");
    if !manifest.is_file() {
        return Err("В пакете отсутствует manifest.json.".to_owned());
    }
    set_manifest_key(&manifest, &public_key)?;
    let destination = root.join(&id);
    let backup = root.join(format!(".backup-{id}"));
    if backup.exists() {
        fs::remove_dir_all(&backup).map_err(|error| error.to_string())?;
    }
    if destination.exists() {
        fs::rename(&destination, &backup).map_err(|error| error.to_string())?;
    }
    if let Err(error) = fs::rename(&staging, &destination) {
        if backup.exists() {
            fs::rename(&backup, &destination).ok();
        }
        return Err(format!("Не удалось сохранить расширение: {error}"));
    }
    if backup.exists() {
        fs::remove_dir_all(backup).ok();
    }
    PENDING_REMOVALS
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&id);
    Ok(id)
}

pub fn request_restart() {
    RESTART_REQUESTED.store(true, Ordering::SeqCst);
}

pub fn is_restart_requested() -> bool {
    RESTART_REQUESTED.load(Ordering::SeqCst)
}

pub fn restart_if_requested() {
    if !RESTART_REQUESTED.swap(false, Ordering::SeqCst) {
        return;
    }
    if let Ok(executable) = std::env::current_exe() {
        std::process::Command::new(executable).spawn().ok();
    }
}

fn extension_id(name: &str) -> Option<String> {
    let id = name.split('_').next()?;
    (id.len() == 32
        && id.bytes().all(|character| {
            character.is_ascii_alphabetic() && character.to_ascii_lowercase() <= b'p'
        }))
    .then(|| id.to_ascii_lowercase())
}

fn set_manifest_key(path: &Path, public_key: &[u8]) -> Result<(), String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("Не удалось прочитать manifest.json: {error}"))?;
    let mut manifest = parse_json_str(&text)
        .map_err(|_| "Не удалось разобрать manifest.json.".to_owned())?
        .into_object()
        .ok_or_else(|| "manifest.json не является JSON-объектом.".to_owned())?;
    let encoded = encode_base64(public_key);
    manifest.insert("key".to_owned(), JsonValue::String(encoded));
    let json = write_json_pretty(&JsonValue::Object(manifest));
    if json.trim().is_empty() {
        return Err("Не удалось сериализовать manifest.json.".to_owned());
    }
    fs::write(path, format!("{json}\n"))
        .map_err(|error| format!("Не удалось записать manifest.json: {error}"))
}

#[cfg(test)]
fn crx_public_key(bytes: &[u8], expected_id: &str) -> Result<Vec<u8>, String> {
    crx_identity(bytes, Some(expected_id)).map(|(_, key)| key)
}

fn crx_identity(bytes: &[u8], expected_id: Option<&str>) -> Result<(String, Vec<u8>), String> {
    if bytes.get(..4) != Some(b"Cr24") || bytes.len() < 16 {
        return Err("Файл не является корректным CRX-пакетом.".to_owned());
    }
    let version = crx_number(bytes, 4)?;
    let (public_keys, signed_id) = match version {
        2 => {
            let end = 16usize
                .checked_add(crx_number(bytes, 8)?)
                .ok_or_else(|| "Некорректный размер ключа CRX.".to_owned())?;
            (
                vec![
                    bytes
                        .get(16..end)
                        .filter(|key| !key.is_empty())
                        .ok_or_else(|| "В CRX2 отсутствует открытый ключ.".to_owned())?,
                ],
                None,
            )
        }
        3 => {
            let end = 12usize
                .checked_add(crx_number(bytes, 8)?)
                .ok_or_else(|| "Некорректный размер заголовка CRX.".to_owned())?;
            let header = bytes
                .get(12..end)
                .ok_or_else(|| "Некорректный заголовок CRX3.".to_owned())?;
            let mut public_keys = Vec::new();
            for proof_field in [2, 3] {
                for proof in protobuf_bytes_fields(header, proof_field)? {
                    if let Some(key) = protobuf_bytes_fields(proof, 1)?
                        .into_iter()
                        .find(|key| !key.is_empty())
                    {
                        public_keys.push(key);
                    }
                }
            }
            if public_keys.is_empty() {
                return Err("В CRX3 отсутствует открытый ключ.".to_owned());
            }
            let signed_id = protobuf_bytes_fields(header, 10000)
                .ok()
                .and_then(|entries| entries.into_iter().next())
                .and_then(|signed_data| protobuf_bytes_fields(signed_data, 1).ok())
                .and_then(|ids| ids.into_iter().find(|raw| raw.len() == 16))
                .and_then(encode_extension_id);
            (public_keys, signed_id)
        }
        _ => return Err("Неподдерживаемая версия CRX-пакета.".to_owned()),
    };

    if let Some(expected_id) = expected_id {
        let mut actual_ids = Vec::new();
        for public_key in public_keys {
            let actual_id = public_key_id(public_key)?;
            if actual_id == expected_id {
                return Ok((actual_id, public_key.to_vec()));
            }
            actual_ids.push(actual_id);
        }
        return Err(format!(
            "ID открытых ключей CRX ({}) не совпадают с ID установки ({expected_id}).",
            actual_ids.join(", ")
        ));
    }

    let mut parsed = Vec::with_capacity(public_keys.len());
    for public_key in public_keys {
        let actual_id = public_key_id(public_key)?;
        if extension_id(&actual_id).is_some() {
            parsed.push((actual_id, public_key));
        }
    }
    if let Some(ref signed_id) = signed_id
        && let Some((id, key)) = parsed.iter().find(|(id, _)| id == signed_id)
    {
        return Ok((id.clone(), key.to_vec()));
    }
    parsed
        .into_iter()
        .next()
        .map(|(id, key)| (id, key.to_vec()))
        .ok_or_else(|| "Не удалось определить идентификатор расширения.".to_owned())
}

fn crx_number(bytes: &[u8], offset: usize) -> Result<usize, String> {
    let number = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| "Некорректный заголовок CRX.".to_owned())?;
    Ok(u32::from_le_bytes(number.try_into().expect("CRX number")) as usize)
}

fn protobuf_bytes_fields(bytes: &[u8], wanted_field: u32) -> Result<Vec<&[u8]>, String> {
    let mut position = 0usize;
    let mut result = Vec::new();
    while position < bytes.len() {
        let tag = protobuf_varint(bytes, &mut position)?;
        let field = u32::try_from(tag >> 3)
            .ok()
            .filter(|field| *field != 0)
            .ok_or_else(|| "Некорректное поле protobuf в CRX.".to_owned())?;
        match tag & 7 {
            0 => {
                protobuf_varint(bytes, &mut position)?;
            }
            1 => {
                position = position
                    .checked_add(8)
                    .filter(|position| *position <= bytes.len())
                    .ok_or_else(|| "Некорректное поле protobuf в CRX.".to_owned())?;
            }
            2 => {
                let length = usize::try_from(protobuf_varint(bytes, &mut position)?)
                    .map_err(|_| "Некорректная длина protobuf в CRX.".to_owned())?;
                let end = position
                    .checked_add(length)
                    .ok_or_else(|| "Некорректная длина protobuf в CRX.".to_owned())?;
                let value = bytes
                    .get(position..end)
                    .ok_or_else(|| "Некорректная длина protobuf в CRX.".to_owned())?;
                position = end;
                if field == wanted_field {
                    result.push(value);
                }
            }
            5 => {
                position = position
                    .checked_add(4)
                    .filter(|position| *position <= bytes.len())
                    .ok_or_else(|| "Некорректное поле protobuf в CRX.".to_owned())?;
            }
            _ => return Err("Неподдерживаемый тип поля protobuf в CRX.".to_owned()),
        }
    }
    Ok(result)
}

fn protobuf_varint(bytes: &[u8], position: &mut usize) -> Result<u64, String> {
    let mut value = 0u64;
    for index in 0..10 {
        let byte = *bytes
            .get(*position)
            .ok_or_else(|| "Некорректный varint protobuf в CRX.".to_owned())?;
        *position += 1;
        if index == 9 && byte > 1 {
            return Err("Переполнение varint protobuf в CRX.".to_owned());
        }
        value |= u64::from(byte & 0x7F) << (index * 7);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("Некорректный varint protobuf в CRX.".to_owned())
}

struct AlgorithmHandle(*mut core::ffi::c_void);

impl Drop for AlgorithmHandle {
    fn drop(&mut self) {
        unsafe { BCryptCloseAlgorithmProvider(self.0, 0) };
    }
}

struct HashHandle(*mut core::ffi::c_void);

impl Drop for HashHandle {
    fn drop(&mut self) {
        unsafe { BCryptDestroyHash(self.0) };
    }
}

fn encode_extension_id(bytes: &[u8]) -> Option<String> {
    (bytes.len() == 16).then(|| {
        bytes
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0x0F])
            .map(|nibble| char::from(b'a' + nibble))
            .collect()
    })
}

fn public_key_id(public_key: &[u8]) -> Result<String, String> {
    let hash = sha256(public_key)?;
    encode_extension_id(&hash[..16])
        .ok_or_else(|| "Некорректная длина SHA-256 при вычислении ID.".to_owned())
}

fn sha256(bytes: &[u8]) -> Result<[u8; 32], String> {
    unsafe {
        let mut algorithm = AlgorithmHandle(ptr::null_mut());
        let algorithm_name = wide_null("SHA256");
        let status =
            BCryptOpenAlgorithmProvider(&mut algorithm.0, algorithm_name.as_ptr(), ptr::null(), 0);
        if status < 0 {
            return Err(format!("BCryptOpenAlgorithmProvider: {status:#x}"));
        }
        let object_length = bcrypt_property(&algorithm, "ObjectLength")? as usize;
        let hash_length = bcrypt_property(&algorithm, "HashDigestLength")? as usize;
        if hash_length != 32 || object_length == 0 {
            return Err("Windows CNG вернул неверные параметры SHA-256".to_owned());
        }
        let mut object = vec![0u8; object_length];
        let mut hash = HashHandle(ptr::null_mut());
        let status = BCryptCreateHash(
            algorithm.0,
            &mut hash.0,
            object.as_mut_ptr(),
            object.len() as u32,
            ptr::null(),
            0,
            0,
        );
        if status < 0 {
            return Err(format!("BCryptCreateHash: {status:#x}"));
        }
        let status = BCryptHashData(hash.0, bytes.as_ptr(), bytes.len() as u32, 0);
        if status < 0 {
            return Err(format!("BCryptHashData: {status:#x}"));
        }
        let mut output = [0u8; 32];
        let status = BCryptFinishHash(hash.0, output.as_mut_ptr(), output.len() as u32, 0);
        if status < 0 {
            return Err(format!("BCryptFinishHash: {status:#x}"));
        }
        Ok(output)
    }
}

fn bcrypt_property(algorithm: &AlgorithmHandle, name: &str) -> Result<u32, String> {
    unsafe {
        let property = wide_null(name);
        let mut value = 0u32;
        let mut written = 0u32;
        let status = BCryptGetProperty(
            algorithm.0,
            property.as_ptr(),
            &mut value as *mut u32 as *mut u8,
            mem::size_of::<u32>() as u32,
            &mut written,
            0,
        );
        if status < 0 || written != mem::size_of::<u32>() as u32 {
            Err(format!("BCryptGetProperty({name}): {status:#x}"))
        } else {
            Ok(value)
        }
    }
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

fn crx_zip_offset(bytes: &[u8]) -> Result<usize, String> {
    if bytes.get(..4) != Some(b"Cr24") || bytes.len() < 16 {
        return Err("Файл не является корректным CRX-пакетом.".to_owned());
    }
    let number = |offset| {
        u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("CRX header")) as usize
    };
    let version = number(4);
    let offset = match version {
        2 => 16usize
            .checked_add(number(8))
            .and_then(|offset| offset.checked_add(number(12))),
        3 => 12usize.checked_add(number(8)),
        _ => None,
    }
    .filter(|offset| *offset < bytes.len())
    .ok_or_else(|| "Неподдерживаемая версия CRX-пакета.".to_owned())?;
    if bytes.get(offset..offset + 2) != Some(b"PK") {
        return Err("В CRX отсутствуют данные расширения.".to_owned());
    }
    Ok(offset)
}

fn validate_archive(package: &Path) -> Result<(), String> {
    let output = tar()
        .arg("-tf")
        .arg(package)
        .output()
        .map_err(|error| format!("Не удалось проверить CRX: {error}"))?;
    if !output.status.success() {
        return Err("CRX содержит повреждённый ZIP-архив.".to_owned());
    }
    let listing = String::from_utf8_lossy(&output.stdout);
    if listing.lines().count() > 8192 {
        return Err("Слишком много файлов в расширении.".to_owned());
    }
    for entry in listing.lines() {
        let path = entry.trim().replace('\\', "/");
        let candidate = Path::new(&path);
        if path.starts_with('/')
            || candidate
                .components()
                .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
        {
            return Err("CRX содержит небезопасные пути файлов.".to_owned());
        }
    }
    Ok(())
}

fn extract_archive(package: &Path, destination: &Path) -> Result<(), String> {
    let status = tar()
        .arg("-xf")
        .arg(package)
        .arg("-C")
        .arg(destination)
        .status()
        .map_err(|error| format!("Не удалось распаковать CRX: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("Не удалось распаковать расширение.".to_owned())
    }
}

fn tar() -> Command {
    use std::os::windows::process::CommandExt;
    let mut command = Command::new(r"C:\Windows\System32\tar.exe");
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pb_varint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let mut byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            bytes.push(byte);
            if value == 0 {
                return bytes;
            }
        }
    }

    fn pb_field(number: u32, value: &[u8]) -> Vec<u8> {
        let mut bytes = pb_varint(u64::from(number) << 3 | 2);
        bytes.extend(pb_varint(value.len() as u64));
        bytes.extend(value);
        bytes
    }

    fn resolve_name(
        name: &str,
        default_locale: Option<&str>,
        current_locale: &str,
        messages: &[(&str, &str, &str)],
    ) -> String {
        localized_name_with(name, default_locale, current_locale, None, |locale, key| {
            messages
                .iter()
                .find(|(message_locale, message_key, _)| {
                    *message_locale == locale && *message_key == key
                })
                .map(|(_, _, message)| (*message).to_owned())
        })
    }

    #[test]
    fn nested_message_is_read_before_the_json_owner_is_dropped() {
        use std::{cell::Cell, collections::HashMap, rc::Rc};

        struct Messages {
            entries: HashMap<String, HashMap<String, String>>,
            alive: Rc<Cell<bool>>,
        }

        impl Drop for Messages {
            fn drop(&mut self) {
                self.alive.set(false);
            }
        }

        let alive = Rc::new(Cell::new(true));
        let alive_during_read = alive.clone();
        {
            let messages = Messages {
                entries: HashMap::from([(
                    "extName".to_owned(),
                    HashMap::from([
                        ("message".to_owned(), "uBlock Origin Lite".to_owned()),
                        ("description".to_owned(), "extension name.".to_owned()),
                    ]),
                )]),
                alive: alive.clone(),
            };
            let resolved = read_nested_message(
                &messages,
                |messages| messages.entries.get("extName").cloned(),
                |message| {
                    assert!(alive_during_read.get());
                    message.get("message").cloned()
                },
            );
            assert_eq!(resolved.as_deref(), Some("uBlock Origin Lite"));
        }
        assert!(!alive.get());
    }

    #[test]
    fn unresolved_localization_uses_short_name() {
        let name = localized_name_with(
            "__MSG_extName__",
            Some("en"),
            "ru",
            Some("uBO Lite"),
            |_, _| None,
        );
        assert_eq!(name, "uBO Lite");
    }

    #[test]
    fn localization_prefers_the_current_locale() {
        let messages = [
            ("en", "extension_name", "English name"),
            ("ru", "extension_name", "Русское имя"),
        ];
        assert_eq!(
            resolve_name("__MSG_extension_name__", Some("en"), "ru", &messages,),
            "Русское имя"
        );
    }

    #[test]
    fn localization_uses_regional_and_language_fallbacks() {
        let messages = [("pt", "extension_name", "Nome em português")];
        assert_eq!(
            resolve_name("__MSG_extension_name__", Some("en"), "pt-BR", &messages,),
            "Nome em português"
        );
        let messages = [
            ("pt", "extension_name", "Nome em português"),
            ("pt_BR", "extension_name", "Nome brasileiro"),
        ];
        assert_eq!(
            resolve_name("__MSG_extension_name__", Some("en"), "pt-BR", &messages,),
            "Nome brasileiro"
        );
    }

    #[test]
    fn localization_falls_back_when_a_message_is_missing() {
        let messages = [
            ("ru", "other_message", "Другое"),
            ("en", "extension_name", "English name"),
        ];
        assert_eq!(
            resolve_name("__MSG_extension_name__", Some("en"), "ru", &messages,),
            "English name"
        );
    }

    #[test]
    fn localization_falls_back_to_the_default_language() {
        let messages = [("en", "extension_name", "English name")];
        assert_eq!(
            resolve_name("__MSG_extension_name__", Some("en_GB"), "fr-CA", &messages,),
            "English name"
        );
    }

    #[test]
    fn unresolved_localization_has_a_readable_fallback() {
        assert_eq!(
            resolve_name("__MSG_extension_name__", Some("en"), "ru", &[]),
            "Расширение"
        );
        assert_eq!(
            resolve_name("Plain extension", Some("en"), "ru", &[]),
            "Plain extension"
        );
    }

    #[test]
    fn locale_fallbacks_are_normalized_deduplicated_and_safe() {
        assert_eq!(
            locale_candidates("pt-BR", Some("en-GB")),
            ["pt_BR", "pt", "en_GB", "en"]
        );
        assert_eq!(locale_candidates("en_US", Some("en-US")), ["en_US", "en"]);
        assert_eq!(locale_candidates("../ru", Some("en")), ["en"]);
    }

    #[test]
    fn recognizes_only_official_web_store_downloads() {
        assert!(is_web_store_download(
            "https://clients2.google.com/service/update2/crx?response=redirect",
            "extension.crx"
        ));
        assert!(is_web_store_download(
            "https://clients2.googleusercontent.com/crx/blobs/package",
            "EXTENSION.CRX"
        ));
        assert!(!is_web_store_download(
            "https://example.com/service/update2/crx",
            "extension.crx"
        ));
        assert!(!is_web_store_download(
            "https://clients2.google.com/service/update2/crx",
            "extension.zip"
        ));
    }

    #[test]
    fn extension_resources_stay_inside_the_extension_origin() {
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        assert_eq!(
            extension_url(id, "popup.html").as_deref(),
            Some("chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/popup.html")
        );
        assert_eq!(extension_url(id, "../outside.html"), None);
        assert_eq!(extension_url(id, "https://example.com"), None);
        assert_eq!(extension_url(id, "C:/outside.html"), None);
    }

    #[test]
    fn extracts_crx2_public_keys_and_verifies_their_ids() {
        const ABC_ID: &str = "lkhibglpipabmpokebebeanofnkocccd";
        let key = b"abc";
        let mut crx = b"Cr24\x02\0\0\0".to_vec();
        crx.extend((key.len() as u32).to_le_bytes());
        crx.extend(1u32.to_le_bytes());
        crx.extend(key);
        crx.extend([0, b'P', b'K']);
        assert_eq!(public_key_id(key).as_deref(), Ok(ABC_ID));
        assert_eq!(crx_public_key(&crx, ABC_ID), Ok(key.to_vec()));
        assert!(crx_public_key(&crx, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());
    }

    #[test]
    fn extracts_crx3_public_keys_from_protobuf_headers() {
        const ABC_ID: &str = "lkhibglpipabmpokebebeanofnkocccd";
        let proof = pb_field(1, b"abc");
        let other_proof = pb_field(1, b"other");
        let mut header = pb_field(2, &other_proof);
        header.extend(pb_field(2, &proof));
        header.extend(pb_field(10000, b"signed header"));
        let mut crx = b"Cr24\x03\0\0\0".to_vec();
        crx.extend((header.len() as u32).to_le_bytes());
        crx.extend(header);
        crx.extend(b"PK");
        assert_eq!(crx_public_key(&crx, ABC_ID), Ok(b"abc".to_vec()));
    }

    #[test]
    fn extracts_crx2_and_crx3_identity_without_filename_id() {
        const ABC_ID: &str = "lkhibglpipabmpokebebeanofnkocccd";

        let mut crx2 = b"Cr24\x02\0\0\0".to_vec();
        crx2.extend((3u32).to_le_bytes());
        crx2.extend(1u32.to_le_bytes());
        crx2.extend(b"abc");
        crx2.extend([0, b'P', b'K']);
        assert_eq!(
            crx_identity(&crx2, None),
            Ok((ABC_ID.to_owned(), b"abc".to_vec()))
        );
        assert!(crx_identity(&crx2, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).is_err());

        // CRX3 without crx_id picks first proof key; CRX3 with signed_header_data.crx_id matches it
        let proof_abc = pb_field(1, b"abc");
        let proof_other = pb_field(1, b"other");
        let mut header_fallback = pb_field(2, &proof_abc);
        header_fallback.extend(pb_field(2, &proof_other));
        let mut crx3_fallback = b"Cr24\x03\0\0\0".to_vec();
        crx3_fallback.extend((header_fallback.len() as u32).to_le_bytes());
        crx3_fallback.extend(header_fallback);
        crx3_fallback.extend(b"PK");
        assert_eq!(
            crx_identity(&crx3_fallback, None),
            Ok((ABC_ID.to_owned(), b"abc".to_vec()))
        );

        let abc_hash = sha256(b"abc").unwrap();
        let signed_data = pb_field(1, &abc_hash[..16]);
        let mut header_signed = pb_field(2, &proof_other);
        header_signed.extend(pb_field(3, &proof_abc));
        header_signed.extend(pb_field(10000, &signed_data));
        let mut crx3_signed = b"Cr24\x03\0\0\0".to_vec();
        crx3_signed.extend((header_signed.len() as u32).to_le_bytes());
        crx3_signed.extend(header_signed);
        crx3_signed.extend(b"PK");
        assert_eq!(
            crx_identity(&crx3_signed, None),
            Ok((ABC_ID.to_owned(), b"abc".to_vec()))
        );
        assert!(crx_identity(&crx3_signed, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).is_err());
    }

    #[test]
    fn rejects_missing_or_truncated_crx_public_keys() {
        let mut crx2 = b"Cr24\x02\0\0\0".to_vec();
        crx2.extend(100u32.to_le_bytes());
        crx2.extend(0u32.to_le_bytes());
        crx2.extend(b"PK");
        assert!(crx_public_key(&crx2, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());

        let mut crx3 = b"Cr24\x03\0\0\0".to_vec();
        crx3.extend(2u32.to_le_bytes());
        crx3.extend([0x12, 0x05]);
        crx3.extend(b"PK");
        assert!(crx_public_key(&crx3, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").is_err());
        assert!(protobuf_varint(&[0x80], &mut 0).is_err());
    }

    #[test]
    fn parses_crx_headers_and_extension_ids() {
        assert_eq!(
            extension_id("DDKJIAHEJLHFCAFBDDMGIAHCPHECMPFH_2026.crx").as_deref(),
            Some("ddkjiahejlhfcafbddmgiahcphecmpfh")
        );
        assert_eq!(extension_id("not-an-extension.crx"), None);
        let mut crx = b"Cr24\x03\0\0\0\x04\0\0\0abcdPK\x05\x06".to_vec();
        assert_eq!(crx_zip_offset(&crx), Ok(16));
        crx[8] = 255;
        assert!(crx_zip_offset(&crx).is_err());
        assert!(crx_zip_offset(b"not a crx").is_err());
    }

    #[test]
    fn json_parser_handles_bom_escapes_surrogates_and_nested_values() {
        let input = "\u{FEFF}{\"manifest_version\": 3, \"name\": \"Rocket \\uD83D\\uDE80 \\\"Test\\\"\", \"nested\": {\"arr\": [true, false, null, -12.5e2]}}";
        let value = parse_json_str(input).unwrap();
        let object = value.as_object().unwrap();
        assert_eq!(object.get("manifest_version").and_then(JsonValue::as_i64), Some(3));
        assert_eq!(
            object.get("name").and_then(JsonValue::as_str),
            Some("Rocket 🚀 \"Test\"")
        );
        let nested = object.get("nested").and_then(JsonValue::as_object).unwrap();
        assert_eq!(
            nested.get("arr"),
            Some(&JsonValue::Array(vec![
                JsonValue::Bool(true),
                JsonValue::Bool(false),
                JsonValue::Null,
                JsonValue::Number("-12.5e2".to_owned()),
            ]))
        );
        // Reject lone surrogate and trailing garbage
        assert!(parse_json_str("\"\\uD83D\"").is_err());
        assert!(parse_json_str("{} extra").is_err());
        // Reject excessive nesting depth
        let deep = "[".repeat(MAX_JSON_DEPTH + 4) + &"]".repeat(MAX_JSON_DEPTH + 4);
        assert!(parse_json_str(&deep).is_err());
    }

    #[test]
    fn base64_and_manifest_key_roundtrip_preserve_fields() {
        assert_eq!(encode_base64(b"abc"), "YWJj");
        assert_eq!(encode_base64(b"ab"), "YWI=");
        assert_eq!(encode_base64(b"a"), "YQ==");

        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        let manifest_path = temp.join("manifest.json");
        fs::write(
            &manifest_path,
            "\u{FEFF}{\"manifest_version\": 3, \"name\": \"Demo Extension\", \"action\": {\"default_popup\": \"popup.html\"}}",
        )
        .unwrap();

        assert!(is_valid_extension_dir(&temp));
        set_manifest_key(&manifest_path, b"abc").unwrap();
        let updated = read_json(&manifest_path).unwrap();
        assert_eq!(non_empty_string(&updated, "key").as_deref(), Some("YWJj"));
        assert_eq!(
            updated.get("manifest_version").and_then(JsonValue::as_i64),
            Some(3)
        );
        assert!(is_valid_extension_dir(&temp));

        let info = read_extension(&temp, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", true).unwrap();
        assert_eq!(info.name, "Demo Extension");
        assert_eq!(
            info.popup_url.as_deref(),
            Some("chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/popup.html")
        );

        // Invalid manifest_version is rejected
        fs::write(&manifest_path, "{\"manifest_version\": 1, \"name\": \"Old\"}").unwrap();
        assert!(!is_valid_extension_dir(&temp));

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn latest_version_dir_picks_highest_numeric_segments_with_manifest() {
        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-version-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        for version in ["1.2.0_0", "1.10.0_0", "1.10.0_2", "9.9.9_missing", "invalid"] {
            let dir = temp.join(version);
            fs::create_dir_all(&dir).unwrap();
            if version != "9.9.9_missing" && version != "invalid" {
                fs::write(dir.join("manifest.json"), "{}").unwrap();
            }
        }
        let latest = latest_version_dir(&temp).unwrap();
        assert_eq!(latest.file_name().and_then(|n| n.to_str()), Some("1.10.0_2"));
        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn scan_extensions_merges_managed_and_profile_filters_components_and_pending() {
        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-scan-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let managed_root = temp.join("Extensions");
        let profile_dir = temp.join("CEF").join("Default");
        let profile_root = profile_dir.join("Extensions");

        let managed_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let store_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let component_id = "cccccccccccccccccccccccccccccccc";
        let pending_id = "dddddddddddddddddddddddddddddddd";

        fs::create_dir_all(managed_root.join(managed_id)).unwrap();
        fs::write(
            managed_root.join(managed_id).join("manifest.json"),
            r#"{"manifest_version":3,"name":"Alpha Managed","version":"1.0","description":"Managed ext"}"#,
        )
        .unwrap();

        fs::create_dir_all(managed_root.join(pending_id)).unwrap();
        fs::write(
            managed_root.join(pending_id).join("manifest.json"),
            r#"{"manifest_version":3,"name":"Pending Removal"}"#,
        )
        .unwrap();

        // Duplicate ID in profile_root should be overridden by managed_root
        fs::create_dir_all(profile_root.join(managed_id).join("2.0_0")).unwrap();
        fs::write(
            profile_root.join(managed_id).join("2.0_0").join("manifest.json"),
            r#"{"manifest_version":3,"name":"Shadowed Profile"}"#,
        )
        .unwrap();

        let store_ver = profile_root.join(store_id).join("3.4_1");
        fs::create_dir_all(store_ver.join("_locales").join("en")).unwrap();
        fs::write(
            store_ver.join("manifest.json"),
            r#"{"manifest_version":3,"default_locale":"en","name":"Beta Store","version":"3.4","description":"__MSG_extDesc__"}"#,
        )
        .unwrap();
        fs::write(
            store_ver.join("_locales").join("en").join("messages.json"),
            r#"{"extDesc":{"message":"Store description"}}"#,
        )
        .unwrap();

        fs::create_dir_all(profile_root.join(component_id).join("1.0_0")).unwrap();
        fs::write(
            profile_root.join(component_id).join("1.0_0").join("manifest.json"),
            r#"{"manifest_version":3,"name":"Built-in Component"}"#,
        )
        .unwrap();

        fs::write(
            profile_dir.join("Preferences"),
            format!(
                r#"{{"extensions":{{"settings":{{"{component_id}":{{"location":5}},"{store_id}":{{"location":1}}}}}}}}"#
            ),
        )
        .unwrap();

        let pinned = HashSet::from([store_id.to_owned()]);
        let pending = HashSet::from([pending_id.to_owned()]);
        let found = scan_extensions_in(&managed_root, Some(&profile_root), &pinned, &pending);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, managed_id);
        assert_eq!(found[0].version.as_deref(), Some("1.0"));
        assert_eq!(found[0].description.as_deref(), Some("Managed ext"));
        assert!(!found[0].pinned);

        assert_eq!(found[1].id, store_id);
        assert_eq!(found[1].version.as_deref(), Some("3.4"));
        assert_eq!(found[1].description.as_deref(), Some("Store description"));
        assert!(found[1].pinned);

        // Pinning works for profile extension too
        set_pinned_in(&managed_root, Some(&profile_root), &pending, store_id, false).unwrap();
        assert!(read_pinned(&managed_root).is_empty());

        // Uninstall validates ID and cleans up
        let mut pending_mut = pending;
        assert!(uninstall_extension_in(&managed_root, Some(&profile_root), "bad_id", &mut pending_mut).is_err());
        assert!(uninstall_extension_in(&managed_root, Some(&profile_root), "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee", &mut pending_mut).is_err());
        assert_eq!(
            uninstall_extension_in(&managed_root, Some(&profile_root), store_id, &mut pending_mut),
            Ok(true)
        );
        assert!(pending_mut.contains(store_id));
        apply_pending_removals_in(&managed_root, Some(&profile_root), &mut pending_mut);
        assert!(!profile_root.join(store_id).exists());
        assert!(pending_mut.is_empty());

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn uninstall_extension_rejects_traversal_removes_managed_cleans_pinned_and_queues_profile() {
        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-uninstall-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let managed_root = temp.join("Extensions");
        let profile_root = temp.join("CEF").join("Default").join("Extensions");

        let managed_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let kept_pinned_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let profile_id = "cccccccccccccccccccccccccccccccc";
        let upper_managed_id = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

        fs::create_dir_all(managed_root.join(managed_id)).unwrap();
        fs::write(
            managed_root.join(managed_id).join("manifest.json"),
            r#"{"manifest_version":3,"name":"Managed"}"#,
        )
        .unwrap();
        fs::create_dir_all(managed_root.join(kept_pinned_id)).unwrap();
        fs::write(
            managed_root.join(kept_pinned_id).join("manifest.json"),
            r#"{"manifest_version":3,"name":"Kept"}"#,
        )
        .unwrap();
        fs::create_dir_all(profile_root.join(profile_id).join("1.0_0")).unwrap();
        fs::write(
            profile_root.join(profile_id).join("1.0_0").join("manifest.json"),
            r#"{"manifest_version":3,"name":"Profile"}"#,
        )
        .unwrap();
        write_pinned(
            &managed_root,
            &HashSet::from([
                managed_id.to_owned(),
                kept_pinned_id.to_owned(),
                profile_id.to_owned(),
            ]),
        )
        .unwrap();

        let mut pending = HashSet::new();
        for invalid in [
            "",
            "../foo",
            "..\\foo",
            "../aaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa_1",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            assert!(
                uninstall_extension_in(&managed_root, Some(&profile_root), invalid, &mut pending)
                    .is_err(),
                "expected invalid id `{invalid}` to be rejected"
            );
        }
        assert!(
            uninstall_extension_in(
                &managed_root,
                Some(&profile_root),
                "dddddddddddddddddddddddddddddddd",
                &mut pending
            )
            .is_err()
        );
        assert!(pending.is_empty());

        // Uninstall managed extension using uppercase ID: deletes managed dir, cleans pinned, queues pending
        assert_eq!(
            uninstall_extension_in(
                &managed_root,
                Some(&profile_root),
                upper_managed_id,
                &mut pending
            ),
            Ok(true)
        );
        assert!(!managed_root.join(managed_id).exists());
        assert!(pending.contains(managed_id));
        let pinned_after_managed = read_pinned(&managed_root);
        assert!(!pinned_after_managed.contains(managed_id));
        assert!(pinned_after_managed.contains(kept_pinned_id));
        assert!(pinned_after_managed.contains(profile_id));

        // Uninstall profile extension: keeps profile dir until shutdown, cleans pinned, queues pending
        assert_eq!(
            uninstall_extension_in(&managed_root, Some(&profile_root), profile_id, &mut pending),
            Ok(true)
        );
        assert!(profile_root.join(profile_id).exists());
        assert!(pending.contains(profile_id));
        let pinned_after_profile = read_pinned(&managed_root);
        assert_eq!(pinned_after_profile, HashSet::from([kept_pinned_id.to_owned()]));

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn apply_pending_removals_deletes_managed_and_profile_and_clears_set() {
        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-pending-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let managed_root = temp.join("Extensions");
        let profile_root = temp.join("CEF").join("Default").join("Extensions");

        let both_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let profile_only_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let missing_id = "cccccccccccccccccccccccccccccccc";
        let kept_id = "dddddddddddddddddddddddddddddddd";

        fs::create_dir_all(managed_root.join(both_id)).unwrap();
        fs::write(managed_root.join(both_id).join("manifest.json"), "{}").unwrap();
        fs::create_dir_all(profile_root.join(both_id).join("1.0_0")).unwrap();
        fs::create_dir_all(profile_root.join(profile_only_id).join("2.0_0")).unwrap();
        fs::create_dir_all(managed_root.join(kept_id)).unwrap();
        fs::write(managed_root.join(kept_id).join("manifest.json"), "{}").unwrap();

        let mut pending = HashSet::from([
            both_id.to_owned(),
            profile_only_id.to_owned(),
            missing_id.to_owned(),
        ]);
        apply_pending_removals_in(&managed_root, Some(&profile_root), &mut pending);

        assert!(pending.is_empty());
        assert!(!managed_root.join(both_id).exists());
        assert!(!profile_root.join(both_id).exists());
        assert!(!profile_root.join(profile_only_id).exists());
        assert!(managed_root.join(kept_id).exists());

        // Also works with profile_root = None
        let mut pending_managed_only = HashSet::from([kept_id.to_owned()]);
        apply_pending_removals_in(&managed_root, None, &mut pending_managed_only);
        assert!(pending_managed_only.is_empty());
        assert!(!managed_root.join(kept_id).exists());

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn latest_version_dir_handles_edge_cases() {
        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-version-edge-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);

        // Non-existent and empty directories return None
        assert!(latest_version_dir(&temp).is_none());
        fs::create_dir_all(&temp).unwrap();
        assert!(latest_version_dir(&temp).is_none());

        // Regular file with high version name and dirs without manifest or malformed segments are skipped
        fs::write(temp.join("99.0.0_0"), "not a dir").unwrap();
        for invalid in ["1..0", "_1", "1.0_", "v5.0.0_0", "10.0.0_0"] {
            let dir = temp.join(invalid);
            fs::create_dir_all(&dir).unwrap();
            if invalid != "10.0.0_0" {
                fs::write(dir.join("manifest.json"), "{}").unwrap();
            }
        }
        assert!(latest_version_dir(&temp).is_none());

        for valid in ["1.2.0_0", "1.10.0_0", "2.0_0"] {
            let dir = temp.join(valid);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("manifest.json"), "{}").unwrap();
        }
        let latest = latest_version_dir(&temp).unwrap();
        assert_eq!(latest.file_name().and_then(|n| n.to_str()), Some("2.0_0"));

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn set_pinned_validates_existence_pending_and_supports_both_roots() {
        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-pin-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        let managed_root = temp.join("Extensions");
        let profile_root = temp.join("CEF").join("Default").join("Extensions");

        let managed_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let profile_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let pending_id = "cccccccccccccccccccccccccccccccc";

        fs::create_dir_all(managed_root.join(managed_id)).unwrap();
        fs::write(managed_root.join(managed_id).join("manifest.json"), "{}").unwrap();
        fs::create_dir_all(profile_root.join(profile_id).join("1.2_0")).unwrap();
        fs::write(
            profile_root.join(profile_id).join("1.2_0").join("manifest.json"),
            "{}",
        )
        .unwrap();
        fs::create_dir_all(managed_root.join(pending_id)).unwrap();
        fs::write(managed_root.join(pending_id).join("manifest.json"), "{}").unwrap();

        let pending = HashSet::from([pending_id.to_owned()]);

        assert!(set_pinned_in(&managed_root, Some(&profile_root), &pending, "../foo", true).is_err());
        assert!(
            set_pinned_in(
                &managed_root,
                Some(&profile_root),
                &pending,
                "dddddddddddddddddddddddddddddddd",
                true
            )
            .is_err()
        );
        assert!(
            set_pinned_in(&managed_root, Some(&profile_root), &pending, pending_id, true).is_err()
        );

        set_pinned_in(&managed_root, Some(&profile_root), &pending, managed_id, true).unwrap();
        set_pinned_in(&managed_root, Some(&profile_root), &pending, profile_id, true).unwrap();
        assert_eq!(
            read_pinned(&managed_root),
            HashSet::from([managed_id.to_owned(), profile_id.to_owned()])
        );

        set_pinned_in(&managed_root, Some(&profile_root), &pending, managed_id, false).unwrap();
        assert_eq!(
            read_pinned(&managed_root),
            HashSet::from([profile_id.to_owned()])
        );

        let _ = fs::remove_dir_all(&temp);
    }

    #[test]
    fn localized_description_and_component_extension_filtering_work() {
        let resolved_ru = localized_manifest_text_with(
            "__MSG_extDesc__",
            Some("en"),
            "ru",
            |locale, key| match (locale, key) {
                ("ru", "extDesc") => Some("Описание расширения".to_owned()),
                ("en", "extDesc") => Some("Extension description".to_owned()),
                _ => None,
            },
        );
        assert_eq!(resolved_ru.as_deref(), Some("Описание расширения"));

        let fallback_en = localized_manifest_text_with(
            "__MSG_extDesc__",
            Some("en"),
            "ru",
            |locale, key| match (locale, key) {
                ("en", "extDesc") => Some("Fallback description".to_owned()),
                _ => None,
            },
        );
        assert_eq!(fallback_en.as_deref(), Some("Fallback description"));

        let missing = localized_manifest_text_with("__MSG_missing__", Some("en"), "ru", |_, _| {
            Some("   ".to_owned())
        });
        assert!(missing.is_none());
        assert_eq!(
            localized_manifest_text_with("Plain text", Some("en"), "ru", |_, _| None).as_deref(),
            Some("Plain text")
        );
        assert!(localized_manifest_text_with("   ", Some("en"), "ru", |_, _| None).is_none());

        let temp = std::env::temp_dir().join(format!(
            "kockers-ext-component-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        let prefs_path = temp.join("Preferences");
        assert!(component_extension_ids(&prefs_path).is_empty());

        fs::write(
            &prefs_path,
            r#"{"extensions":{"settings":{"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA":{"location":5},"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb":{"location":10},"cccccccccccccccccccccccccccccccc":{"location":1},"dddddddddddddddddddddddddddddddd":{"location":4}}}}"#,
        )
        .unwrap();
        let components = component_extension_ids(&prefs_path);
        assert_eq!(
            components,
            HashSet::from([
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            ])
        );

        let _ = fs::remove_dir_all(&temp);
    }
}
