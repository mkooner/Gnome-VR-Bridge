// SPDX-License-Identifier: GPL-3.0-only
// Line-based VR input protocol parsing.
//
// Protocol (documented in docs/VR_INPUT_PROTOCOL.md):
//   abs <x> <y>            absolute pointer move
//   rel <dx> <dy>          relative pointer move
//   click [btn]            button click (left|right|middle|side|extra|0xNNN)
//   button down|up [btn]   hold/release a pointer button (drag primitive)
//   scroll <steps>         wheel scroll (positive = down)
//   key <code> down|up     raw evdev keycode
//   mod <name> down|up     modifier (shift|ctrl|alt|super)
//   type <text>            type UTF-8 text (keycode mapping)
//   hold <code|name> <ms>  hold key (max 2000 ms)
//   combo <mods...> <key>  key combination, e.g. "combo ctrl alt t"
//   idle                   VR input idle: release device emulation (bug 6)
//   status                 JSON status line
//   ping                   → pong
//
// Responses: "OK\n", "ERR <reason>\n", or payload lines (status/ping).

use crate::keycode;

#[derive(Debug)]
pub enum Command {
    Abs(f64, f64),
    Rel(f64, f64),
    Click(u32),
    ButtonDown(u32),
    ButtonUp(u32),
    Scroll(i32),
    Key(u32, bool),
    Mod(String, bool),
    Type(String),
    Hold(u32, u32),
    Combo(Vec<String>, String),
    /// VR client declares its input idle (pointing gate: controllers down /
    /// ray off the virtual screen). The daemon releases emulation on the
    /// virtual devices so the physical mouse/keyboard are uncontested; the
    /// next input command auto-resumes emulation. Idempotent.
    Idle,
    Status,
    Ping,
}

pub fn parse_line(line: &str) -> Result<Command, String> {
    let line = line.trim();
    if line.is_empty() {
        return Err("empty line".into());
    }
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.collect();

    match cmd {
        "abs" => {
            need(&rest, 2)?;
            Ok(Command::Abs(parse_f64(rest[0], "x")?, parse_f64(rest[1], "y")?))
        }
        "rel" => {
            need(&rest, 2)?;
            Ok(Command::Rel(parse_f64(rest[0], "dx")?, parse_f64(rest[1], "dy")?))
        }
        "click" => {
            let btn = if rest.is_empty() {
                0x110
            } else {
                keycode::parse_button(rest[0]).ok_or_else(|| "bad button".to_string())?
            };
            Ok(Command::Click(btn))
        }
        "button" => {
            need(&rest, 2)?;
            let press = parse_press(rest[0])?;
            let btn = keycode::parse_button(rest[1])
                .ok_or_else(|| "bad button".to_string())?;
            Ok(if press { Command::ButtonDown(btn) } else { Command::ButtonUp(btn) })
        }
        "scroll" => {
            need(&rest, 1)?;
            Ok(Command::Scroll(rest[0].parse().map_err(|_| "bad steps".to_string())?))
        }
        "key" => {
            need(&rest, 2)?;
            let code = parse_keycode(rest[0])?;
            let press = parse_press(rest[1])?;
            Ok(Command::Key(code, press))
        }
        "mod" => {
            need(&rest, 2)?;
            let press = parse_press(rest[1])?;
            if keycode::modifier_keycode(rest[0]).is_none() {
                return Err(format!("unknown modifier '{}'", rest[0]));
            }
            Ok(Command::Mod(rest[0].to_string(), press))
        }
        "type" => {
            // type takes the remainder of the line verbatim (may contain spaces)
            let idx = line.find(' ').ok_or("type needs text".to_string())?;
            Ok(Command::Type(line[idx + 1..].to_string()))
        }
        "hold" => {
            need(&rest, 2)?;
            let code = parse_keycode(rest[0])?;
            let ms: u32 = rest[1].parse().map_err(|_| "bad ms".to_string())?;
            Ok(Command::Hold(code, ms))
        }
        "combo" => {
            if rest.len() < 2 {
                return Err("combo needs at least one modifier and a key".into());
            }
            let key = rest[rest.len() - 1].to_string();
            let mods: Vec<String> = rest[..rest.len() - 1].iter().map(|s| s.to_string()).collect();
            Ok(Command::Combo(mods, key))
        }
        "idle" => Ok(Command::Idle),
        "status" => Ok(Command::Status),
        "ping" => Ok(Command::Ping),
        _ => Err(format!("unknown command '{}'", cmd)),
    }
}

fn need(rest: &[&str], n: usize) -> Result<(), String> {
    if rest.len() < n {
        return Err(format!("expected {} argument(s)", n));
    }
    Ok(())
}

fn parse_f64(s: &str, what: &str) -> Result<f64, String> {
    s.parse::<f64>().map_err(|_| format!("bad {what}"))
}

fn parse_press(s: &str) -> Result<bool, String> {
    match s.to_ascii_lowercase().as_str() {
        "down" | "press" | "1" => Ok(true),
        "up" | "release" | "0" => Ok(false),
        _ => Err(format!("expected down|up, got '{}'", s)),
    }
}

fn parse_keycode(s: &str) -> Result<u32, String> {
    // numeric evdev code, or a named key
    if let Ok(code) = s.parse::<u32>() {
        return Ok(code);
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if let Ok(code) = u32::from_str_radix(hex, 16) {
            return Ok(code);
        }
    }
    keycode::key_name_to_keycode(s).ok_or_else(|| format!("unknown key '{}'", s))
}
