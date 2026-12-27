//! Zero-dependency recursive-descent Pratt calculator, unit converter, DPI helper, and color parser.

use crate::core::{
    ActionItem, ActionKind, BuiltinIcon, Category, ExecOutcome, IconRef, InlineControl,
    LauncherPlugin, QueryCtx, ResultItem,
};

pub struct CalcPlugin;

impl CalcPlugin {
    pub fn new() -> Self {
        Self
    }
}

impl Default for CalcPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl LauncherPlugin for CalcPlugin {
    fn id(&self) -> &'static str {
        "calc"
    }

    fn name(&self) -> &'static str {
        "Calculator & Colors"
    }

    fn description(&self) -> &'static str {
        "Math expressions, hex/binary, % of, DPI scaling, unit conversions, and #hex colors"
    }

    fn category(&self) -> Category {
        Category::Calc
    }

    fn query(&self, ctx: &QueryCtx<'_>, out: &mut Vec<ResultItem>) {
        let trimmed = ctx.trimmed;
        if trimmed.is_empty() {
            if ctx.active_category == Category::Calc {
                out.push(ResultItem {
                    id: "calc:hint".to_string(),
                    plugin_id: self.id(),
                    category: Category::Calc,
                    title: "Type an expression, unit conversion, or #hex color".to_string(),
                    subtitle: "Examples: 1440 / 1.5 · 15% of 240 · 100 lb to kg · #3B82F6"
                        .to_string(),
                    score: 100,
                    icon: IconRef::Builtin(BuiltinIcon::Calc),
                    shortcut_hint: None,
                    badge: Some("Calc".to_string()),
                    inline_control: None,
                    preview_meta: Vec::new(),
                    actions: Vec::new(),
                });
            }
            return;
        }

        let explicit_eq = trimmed.starts_with('=');
        let expr = trimmed.strip_prefix('=').unwrap_or(trimmed).trim();
        if expr.is_empty() {
            return;
        }

        // 1. Live color literal (#RGB, #RRGGBB, #RRGGBBAA).
        if let Some(color) = parse_hex_color(expr) {
            let (h, s, l) = rgb_to_hsl(color.r, color.g, color.b);
            let rgb_str = format!("RGB {}, {}, {}", color.r, color.g, color.b);
            let hsl_str = format!("HSL {h}°, {s}%, {l}%");
            let hex_str = color.hex.clone();
            out.push(ResultItem {
                id: format!("calc:color:{hex_str}|{}|{hsl_str}", rgb_str),
                plugin_id: self.id(),
                category: Category::Calc,
                title: hex_str.clone(),
                subtitle: format!("{rgb_str} · {hsl_str}"),
                score: 950,
                icon: IconRef::Color([color.r, color.g, color.b, color.a]),
                shortcut_hint: Some("↵ Copy"),
                badge: Some("Color".to_string()),
                inline_control: Some(InlineControl::ColorSwatch {
                    rgba: [color.r, color.g, color.b, color.a],
                    hex: hex_str,
                    rgb: rgb_str,
                    hsl: hsl_str,
                    source: "Color Literal".to_string(),
                }),
                preview_meta: vec![
                    ("Format", if color.a == 255 { "HEX / RGB / HSL" } else { "HEX / RGBA / HSL" }.to_string()),
                ],
                actions: vec![
                    ActionItem {
                        label: "Copy HEX",
                        shortcut: "↵",
                        kind: ActionKind::Primary,
                        badge: None,
                        icon: BuiltinIcon::Clipboard,
                    },
                    ActionItem {
                        label: "Copy RGB",
                        shortcut: "Shift+↵",
                        kind: ActionKind::Secondary,
                        badge: None,
                        icon: BuiltinIcon::Clipboard,
                    },
                    ActionItem {
                        label: "Copy HSL",
                        shortcut: "Ctrl+↵",
                        kind: ActionKind::Tertiary,
                        badge: None,
                        icon: BuiltinIcon::Clipboard,
                    },
                ],
            });
            return;
        }

        // 2. Unit conversion (e.g. `100 lb to kg`, `72 f to c`, `2 rem to px`).
        if let Some(conv) = eval_unit_conversion(expr) {
            out.push(build_calc_item(
                self.id(),
                expr,
                &conv.value,
                Some(conv.badge),
                conv.secondary,
                945,
            ));
            return;
        }

        // 3. `X% of Y` percentage helper.
        if let Some(pct) = eval_percent_of(expr) {
            out.push(build_calc_item(
                self.id(),
                expr,
                &pct.value,
                Some("% of".to_string()),
                pct.secondary,
                945,
            ));
            return;
        }

        // 4. Math expression via Pratt parser (only trigger on meaningful expressions).
        if !explicit_eq && ctx.active_category != Category::Calc && !looks_like_math(expr) {
            return;
        }

        let Some(eval) = evaluate_expression(expr) else {
            return;
        };

        let (badge, secondary) = detect_dpi_or_base_hint(expr, &eval);
        out.push(build_calc_item(
            self.id(),
            expr,
            &eval.formatted,
            badge,
            secondary,
            940,
        ));
    }

    fn execute(&self, item_id: &str, action: ActionKind) -> ExecOutcome {
        if let Some(rest) = item_id.strip_prefix("calc:color:") {
            let mut parts = rest.split('|');
            let hex = parts.next().unwrap_or("");
            let rgb = parts.next().unwrap_or(hex);
            let hsl = parts.next().unwrap_or(hex);
            let chosen = match action {
                ActionKind::Secondary => rgb,
                ActionKind::Tertiary => hsl,
                _ => hex,
            };
            return ExecOutcome::CopyToClipboard(chosen.to_string());
        }
        if let Some(rest) = item_id.strip_prefix("calc:val:") {
            let mut parts = rest.splitn(2, '|');
            let val = parts.next().unwrap_or("");
            let expr = parts.next().unwrap_or("");
            return match action {
                ActionKind::Secondary if !expr.is_empty() => {
                    ExecOutcome::CopyToClipboard(format!("{expr} = {val}"))
                }
                _ => ExecOutcome::CopyToClipboard(val.to_string()),
            };
        }
        ExecOutcome::KeepOpen { toast: None }
    }
}

fn build_calc_item(
    plugin_id: &'static str,
    expr: &str,
    value: &str,
    badge: Option<String>,
    secondary: Option<String>,
    score: i32,
) -> ResultItem {
    let subtitle = match (&badge, &secondary) {
        (Some(b), Some(s)) => format!("{b} · {s}"),
        (None, Some(s)) => s.clone(),
        (Some(b), None) => b.clone(),
        (None, None) => format!("= {expr}"),
    };
    ResultItem {
        id: format!("calc:val:{value}|{expr}"),
        plugin_id,
        category: Category::Calc,
        title: value.to_string(),
        subtitle,
        score,
        icon: IconRef::Builtin(BuiltinIcon::Calc),
        shortcut_hint: Some("↵ Copy"),
        badge: badge.clone(),
        inline_control: Some(InlineControl::CalcHero {
            expression: expr.to_string(),
            value: value.to_string(),
            badge,
            secondary,
        }),
        preview_meta: vec![("Expression", expr.to_string())],
        actions: vec![
            ActionItem {
                label: "Copy Result",
                shortcut: "↵",
                kind: ActionKind::Primary,
                badge: None,
                icon: BuiltinIcon::Clipboard,
            },
            ActionItem {
                label: "Copy Equation",
                shortcut: "Shift+↵",
                kind: ActionKind::Secondary,
                badge: None,
                icon: BuiltinIcon::Clipboard,
            },
        ],
    }
}

// ---------------------------------------------------------------------------
// Expression evaluator (Pratt parser)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CalcEval {
    pub value: f64,
    pub formatted: String,
    pub used_radix_literal: bool,
    pub simple_binary: Option<(f64, char, f64, String, String)>,
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Num(f64, String, bool /* radix literal */),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
}

pub fn evaluate_expression(input: &str) -> Option<CalcEval> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return None;
    }
    let used_radix_literal = tokens
        .iter()
        .any(|t| matches!(t, Token::Num(_, _, true)));

    let simple_binary = match tokens.as_slice() {
        [
            Token::Num(a, a_raw, false),
            op @ (Token::Slash | Token::Star),
            Token::Num(b, b_raw, false),
        ] => {
            let ch = if matches!(op, Token::Slash) { '/' } else { '*' };
            Some((*a, ch, *b, a_raw.clone(), b_raw.clone()))
        }
        _ => None,
    };

    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
    };
    let val = parser.parse_bp(0)?;
    if parser.pos != parser.tokens.len() || !val.is_finite() {
        return None;
    }
    Some(CalcEval {
        value: normalize_zero(val),
        formatted: format_number(val),
        used_radix_literal,
        simple_binary,
    })
}

fn looks_like_math(expr: &str) -> bool {
    let lower = expr.to_ascii_lowercase();
    if lower.contains("0x") || lower.contains("0b") {
        return true;
    }
    let has_digit = expr.bytes().any(|b| b.is_ascii_digit());
    let has_op = expr
        .bytes()
        .any(|b| matches!(b, b'+' | b'-' | b'*' | b'/' | b'%' | b'^' | b'(' | b')'));
    has_digit && has_op
}

fn tokenize(input: &str) -> Option<Vec<Token>> {
    let bytes = input.as_bytes();
    let mut i = 0;
    let mut tokens = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match b {
            b'+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            b'*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            b'/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            b'^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'0' if i + 2 <= bytes.len()
                && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B') =>
            {
                let is_hex = matches!(bytes[i + 1], b'x' | b'X');
                let radix = if is_hex { 16 } else { 2 };
                let start = i;
                i += 2;
                let mut clean = String::new();
                while i < bytes.len() {
                    let c = bytes[i];
                    if c == b'_' {
                        i += 1;
                        continue;
                    }
                    let valid = if is_hex {
                        c.is_ascii_hexdigit()
                    } else {
                        matches!(c, b'0' | b'1')
                    };
                    if !valid {
                        break;
                    }
                    clean.push(c as char);
                    i += 1;
                }
                if clean.is_empty() {
                    return None;
                }
                let parsed = u64::from_str_radix(&clean, radix).ok()?;
                let raw = input[start..i].to_string();
                tokens.push(Token::Num(parsed as f64, raw, true));
            }
            b'0'..=b'9' | b'.' => {
                let start = i;
                let mut clean = String::new();
                let mut seen_dot = false;
                while i < bytes.len() {
                    let c = bytes[i];
                    if c.is_ascii_digit() {
                        clean.push(c as char);
                        i += 1;
                    } else if c == b'_' {
                        i += 1;
                    } else if c == b','
                        && i + 3 < bytes.len()
                        && bytes[i + 1].is_ascii_digit()
                        && bytes[i + 2].is_ascii_digit()
                        && bytes[i + 3].is_ascii_digit()
                        && (i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit())
                    {
                        i += 1;
                    } else if c == b'.' && !seen_dot {
                        seen_dot = true;
                        clean.push('.');
                        i += 1;
                    } else {
                        break;
                    }
                }
                // Optional scientific notation exponent (e.g. 1e5, 2.5e-3).
                if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                    let saved = i;
                    clean.push('e');
                    i += 1;
                    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                        clean.push(bytes[i] as char);
                        i += 1;
                    }
                    let exp_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        clean.push(bytes[i] as char);
                        i += 1;
                    }
                    if i == exp_start {
                        // Roll back lone trailing `e`.
                        clean.truncate(clean.len() - (i - saved));
                        i = saved;
                    }
                }
                let val: f64 = clean.parse().ok()?;
                let raw = input[start..i].to_string();
                tokens.push(Token::Num(val, raw, false));
            }
            b'a'..=b'z' | b'A'..=b'Z' => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_ascii_lowercase()));
            }
            _ => return None,
        }
    }

    Some(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn parse_bp(&mut self, min_bp: u8) -> Option<f64> {
        let mut lhs = match self.next()? {
            Token::Num(v, _, _) => *v,
            Token::Plus => self.parse_bp(25)?,
            Token::Minus => -self.parse_bp(25)?,
            Token::LParen => {
                let v = self.parse_bp(0)?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return None;
                }
                v
            }
            Token::Ident(name) => {
                let name = name.clone();
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.next();
                    let arg = self.parse_bp(0)?;
                    if !matches!(self.next(), Some(Token::RParen)) {
                        return None;
                    }
                    match name.as_str() {
                        "sqrt" => arg.sqrt(),
                        "abs" => arg.abs(),
                        "round" => arg.round(),
                        "floor" => arg.floor(),
                        "ceil" => arg.ceil(),
                        "ln" => arg.ln(),
                        "log" => arg.log10(),
                        "sin" => arg.sin(),
                        "cos" => arg.cos(),
                        "tan" => arg.tan(),
                        _ => return None,
                    }
                } else {
                    match name.as_str() {
                        "pi" => std::f64::consts::PI,
                        "tau" => std::f64::consts::TAU,
                        "e" => std::f64::consts::E,
                        _ => return None,
                    }
                }
            }
            _ => return None,
        };

        loop {
            let Some(op) = self.peek() else {
                break;
            };
            // Implicit multiplication for `2(3+4)` or `(2)(3)`.
            if matches!(op, Token::LParen) {
                if 20 < min_bp {
                    break;
                }
                let rhs = self.parse_bp(21)?;
                lhs *= rhs;
                continue;
            }
            let (lbp, rbp) = match op {
                Token::Plus | Token::Minus => (10, 11),
                Token::Star | Token::Slash | Token::Percent => (20, 21),
                Token::Caret => (30, 29), // right-associative
                _ => break,
            };
            if lbp < min_bp {
                break;
            }
            let op = self.next()?.clone();
            let rhs = self.parse_bp(rbp)?;
            lhs = match op {
                Token::Plus => lhs + rhs,
                Token::Minus => lhs - rhs,
                Token::Star => lhs * rhs,
                Token::Slash => {
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs / rhs
                }
                Token::Percent => {
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs % rhs
                }
                Token::Caret => lhs.powf(rhs),
                _ => unreachable!(),
            };
        }

        Some(lhs)
    }
}

fn detect_dpi_or_base_hint(expr: &str, eval: &CalcEval) -> (Option<String>, Option<String>) {
    // DPI ratio helper: e.g. `1440 / 1.5` -> badge `px · 150% DPI`, secondary `1440 × 1.5 = 2,160`.
    if let Some((a, op, b, a_raw, b_raw)) = &eval.simple_binary {
        const DPI_SCALES: [f64; 7] = [1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0];
        if *op == '/' && *a >= 100.0 && DPI_SCALES.iter().any(|s| (*s - *b).abs() < 1e-6) {
            let pct = (*b * 100.0).round() as i32;
            let badge = format!("px · {pct}% DPI");
            let secondary = format!("{a_raw} × {b_raw} = {}", format_number(a * b));
            return (Some(badge), Some(secondary));
        }
        if *op == '*' && *a >= 100.0 && DPI_SCALES.iter().any(|s| (*s - *b).abs() < 1e-6) {
            let pct = (*b * 100.0).round() as i32;
            let badge = format!("px · {pct}% DPI");
            let secondary = format!("{a_raw} ÷ {b_raw} = {}", format_number(a / b));
            return (Some(badge), Some(secondary));
        }
    }

    // Hex / binary secondary readout for non-negative integers up to u32::MAX.
    if eval.used_radix_literal && is_integral_u32(eval.value) {
        let n = eval.value.round() as u32;
        let is_hex_input = expr.to_ascii_lowercase().contains("0x");
        let badge = if is_hex_input { "HEX → DEC" } else { "BIN → DEC" };
        let secondary = format!("0x{n:X} · 0b{n:b}");
        return (Some(badge.to_string()), Some(secondary));
    }

    if is_integral_u32(eval.value) && expr.contains('^') && eval.value >= 16.0 {
        let n = eval.value.round() as u32;
        return (None, Some(format!("0x{n:X}")));
    }

    (None, None)
}

fn is_integral_u32(v: f64) -> bool {
    v.is_finite() && v >= 0.0 && v <= u32::MAX as f64 && (v - v.round()).abs() < 1e-9
}

// ---------------------------------------------------------------------------
// Percentage helper (`X% of Y`)
// ---------------------------------------------------------------------------

struct HelperResult {
    value: String,
    badge: String,
    secondary: Option<String>,
}

fn eval_percent_of(expr: &str) -> Option<HelperResult> {
    let lower = expr.to_ascii_lowercase();
    let idx = lower.find("% of ")?;
    let lhs_str = expr[..idx].trim();
    let rhs_str = expr[idx + 5..].trim();
    if lhs_str.is_empty() || rhs_str.is_empty() {
        return None;
    }
    let lhs = evaluate_expression(lhs_str)?.value;
    let rhs = evaluate_expression(rhs_str)?.value;
    let result = (lhs / 100.0) * rhs;
    if !result.is_finite() {
        return None;
    }
    Some(HelperResult {
        value: format_number(result),
        badge: "% of".to_string(),
        secondary: Some(format!(
            "{} + {} = {} · {} − {} = {}",
            format_number(rhs),
            format_number(result),
            format_number(rhs + result),
            format_number(rhs),
            format_number(result),
            format_number(rhs - result),
        )),
    })
}

// ---------------------------------------------------------------------------
// Unit conversions
// ---------------------------------------------------------------------------

fn eval_unit_conversion(expr: &str) -> Option<HelperResult> {
    let lower = expr.trim().to_ascii_lowercase();
    let (left, to_raw) = if let Some(pair) = lower.rsplit_once(" to ") {
        pair
    } else if let Some(pair) = lower.rsplit_once(" -> ") {
        pair
    } else if let Some(pair) = lower.rsplit_once(" in ") {
        pair
    } else {
        return None;
    };

    let to_unit = normalize_unit(to_raw.trim())?;
    let left = left.trim();
    let split = left
        .char_indices()
        .rev()
        .find(|&(_, c)| !c.is_ascii_alphabetic())
        .map(|(i, c)| i + c.len_utf8())?;
    let num_str = left[..split].trim_end_matches(|c: char| c.is_whitespace() || c == '°');
    let from_raw = left[split..].trim();
    if num_str.is_empty() || from_raw.is_empty() {
        return None;
    }
    let from_unit = normalize_unit(from_raw)?;
    let val = evaluate_expression(num_str)?.value;

    let (converted, badge, secondary) = match (from_unit, to_unit) {
        ("lb", "kg") => (val * 0.453_592_37, "lb → kg", None),
        ("kg", "lb") => (val / 0.453_592_37, "kg → lb", None),
        ("mi", "km") => (val * 1.609_344, "mi → km", None),
        ("km", "mi") => (val / 1.609_344, "km → mi", None),
        ("f", "c") => ((val - 32.0) * 5.0 / 9.0, "°F → °C", None),
        ("c", "f") => (val * 9.0 / 5.0 + 32.0, "°C → °F", None),
        ("in", "cm") => (val * 2.54, "in → cm", None),
        ("cm", "in") => (val / 2.54, "cm → in", None),
        ("gb", "mb") => (
            val * 1024.0,
            "GB → MB",
            Some(format!("Decimal SI: {} MB", format_number(val * 1000.0))),
        ),
        ("mb", "gb") => (
            val / 1024.0,
            "MB → GB",
            Some(format!("Decimal SI: {} GB", format_number(val / 1000.0))),
        ),
        ("rem", "px") => (val * 16.0, "rem → px", Some("@ 16px root".to_string())),
        ("px", "rem") => (val / 16.0, "px → rem", Some("@ 16px root".to_string())),
        _ => return None,
    };

    let suffix = match to_unit {
        "c" => "°C",
        "f" => "°F",
        "gb" => "GB",
        "mb" => "MB",
        u => u,
    };
    Some(HelperResult {
        value: format!("{} {suffix}", format_number(converted)),
        badge: badge.to_string(),
        secondary,
    })
}

fn normalize_unit(raw: &str) -> Option<&'static str> {
    match raw {
        "lb" | "lbs" | "pound" | "pounds" => Some("lb"),
        "kg" | "kgs" | "kilogram" | "kilograms" => Some("kg"),
        "mi" | "mile" | "miles" => Some("mi"),
        "km" | "kms" | "kilometer" | "kilometers" => Some("km"),
        "f" | "degf" | "fahrenheit" => Some("f"),
        "c" | "degc" | "celsius" => Some("c"),
        "in" | "inch" | "inches" => Some("in"),
        "cm" | "cms" | "centimeter" | "centimeters" => Some("cm"),
        "gb" | "gib" => Some("gb"),
        "mb" | "mib" => Some("mb"),
        "rem" => Some("rem"),
        "px" => Some("px"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Number formatting
// ---------------------------------------------------------------------------

fn normalize_zero(v: f64) -> f64 {
    if v.abs() < 1e-12 { 0.0 } else { v }
}

pub fn format_number(raw: f64) -> String {
    let v = normalize_zero(raw);
    if !v.is_finite() {
        return "NaN".to_string();
    }
    let abs = v.abs();
    if abs != 0.0 && !(1e-6..1e15).contains(&abs) {
        return format!("{v:.6e}");
    }
    let formatted = if (v - v.round()).abs() < 1e-9 && abs < 1e15 {
        format!("{}", v.round() as i64)
    } else {
        let mut s = format!("{v:.6}");
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
        s
    };
    add_thousands_commas(&formatted)
}

fn add_thousands_commas(s: &str) -> String {
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    if int_part.len() <= 3 {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + int_part.len() / 3);
    if neg {
        out.push('-');
    }
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (int_part.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    if let Some(f) = frac_part {
        out.push('.');
        out.push_str(f);
    }
    out
}

// ---------------------------------------------------------------------------
// Hex color parsing + RGB -> HSL
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
    pub hex: String,
}

pub fn parse_hex_color(input: &str) -> Option<ParsedColor> {
    let hex = input.trim().strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        3 => {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            Some(ParsedColor {
                r,
                g,
                b,
                a: 255,
                hex: format!("#{r:02X}{g:02X}{b:02X}"),
            })
        }
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            Some(ParsedColor {
                r,
                g,
                b,
                a: 255,
                hex: format!("#{r:02X}{g:02X}{b:02X}"),
            })
        }
        8 => {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
            Some(ParsedColor {
                r,
                g,
                b,
                a,
                hex: format!("#{r:02X}{g:02X}{b:02X}{a:02X}"),
            })
        }
        _ => None,
    }
}

pub fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (u16, u8, u8) {
    let rf = r as f64 / 255.0;
    let gf = g as f64 / 255.0;
    let bf = b as f64 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let delta = max - min;
    let l = (max + min) * 0.5;

    if delta < 1e-9 {
        return (0, 0, (l * 100.0).round() as u8);
    }

    let s = delta / (1.0 - (2.0 * l - 1.0).abs());
    let mut h = if (max - rf).abs() < 1e-9 {
        60.0 * (((gf - bf) / delta).rem_euclid(6.0))
    } else if (max - gf).abs() < 1e-9 {
        60.0 * (((bf - rf) / delta) + 2.0)
    } else {
        60.0 * (((rf - gf) / delta) + 4.0)
    };
    if h >= 359.5 {
        h = 0.0;
    }
    (
        h.round() as u16,
        (s * 100.0).round() as u8,
        (l * 100.0).round() as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn precedence_parens_and_unary() {
        assert_eq!(evaluate_expression("2 + 3 * 4").unwrap().value, 14.0);
        assert_eq!(evaluate_expression("(2 + 3) * 4").unwrap().value, 20.0);
        assert_eq!(evaluate_expression("2 ^ 3 ^ 2").unwrap().value, 512.0);
        assert_eq!(evaluate_expression("-2^2").unwrap().value, -4.0);
        assert_eq!(evaluate_expression("(-2)^2").unwrap().value, 4.0);
        assert_eq!(evaluate_expression("2^-3").unwrap().value, 0.125);
        assert_eq!(evaluate_expression("10 % 3").unwrap().value, 1.0);
        assert_eq!(evaluate_expression("2(3 + 4)").unwrap().value, 14.0);
    }

    #[test]
    fn hex_and_binary_literals() {
        assert_eq!(evaluate_expression("0xFF").unwrap().value, 255.0);
        assert_eq!(evaluate_expression("0x10 + 0b1010").unwrap().value, 26.0);
        assert_eq!(evaluate_expression("0b1111_0000").unwrap().value, 240.0);
        let eval = evaluate_expression("0x3B").unwrap();
        let (badge, sec) = detect_dpi_or_base_hint("0x3B", &eval);
        assert_eq!(badge.as_deref(), Some("HEX → DEC"));
        assert_eq!(sec.as_deref(), Some("0x3B · 0b111011"));
    }

    #[test]
    fn percent_of_and_dpi_helper() {
        assert_eq!(eval_percent_of("15% of 240").unwrap().value, "36");
        let eval = evaluate_expression("1440 / 1.5").unwrap();
        assert_eq!(eval.formatted, "960");
        let (badge, sec) = detect_dpi_or_base_hint("1440 / 1.5", &eval);
        assert_eq!(badge.as_deref(), Some("px · 150% DPI"));
        assert_eq!(sec.as_deref(), Some("1440 × 1.5 = 2,160"));
    }

    #[test]
    fn unit_conversions() {
        assert!(eval_unit_conversion("100 lb to kg").unwrap().value.starts_with("45.359"));
        assert!(eval_unit_conversion("10 kg to lb").unwrap().value.starts_with("22.046"));
        assert!(eval_unit_conversion("1 mi to km").unwrap().value.starts_with("1.609"));
        assert!(eval_unit_conversion("1.609344 km to mi").unwrap().value.starts_with("1 "));
        assert_eq!(eval_unit_conversion("32 f to c").unwrap().value, "0 °C");
        assert_eq!(eval_unit_conversion("100 c to f").unwrap().value, "212 °F");
        assert_eq!(eval_unit_conversion("10 in to cm").unwrap().value, "25.4 cm");
        assert_eq!(eval_unit_conversion("25.4 cm to in").unwrap().value, "10 in");
        assert_eq!(eval_unit_conversion("2 gb to mb").unwrap().value, "2,048 MB");
        assert_eq!(eval_unit_conversion("2048 mb to gb").unwrap().value, "2 GB");
        assert_eq!(eval_unit_conversion("2 rem to px").unwrap().value, "32 px");
        assert_eq!(eval_unit_conversion("24 px to rem").unwrap().value, "1.5 rem");
    }

    #[test]
    fn color_parsing_exact() {
        let c = parse_hex_color("#3B82F6").unwrap();
        assert_eq!((c.r, c.g, c.b, c.a), (59, 130, 246, 255));
        assert_eq!(c.hex, "#3B82F6");
        let (h, s, l) = rgb_to_hsl(c.r, c.g, c.b);
        assert_eq!((h, s, l), (217, 91, 60));

        let short = parse_hex_color("#0af").unwrap();
        assert_eq!(short.hex, "#00AAFF");
    }

    #[test]
    fn rejects_plain_words() {
        assert!(!looks_like_math("chrome"));
        assert!(!looks_like_math("42"));
        assert!(evaluate_expression("settings").is_none());
    }
}
