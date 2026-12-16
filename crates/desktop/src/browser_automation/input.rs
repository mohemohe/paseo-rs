use super::{Command, Value};
use crate::browser_webview::{InputModifiers, MouseButton, NativeInput};

pub(crate) enum Input {
    Events(Vec<NativeInput>),
    Text(String),
}

pub(crate) type SendInput = Box<dyn Fn(Input) -> Result<(), String>>;

fn modifiers<'a>(keys: impl Iterator<Item = &'a str>) -> InputModifiers {
    let mut flags = InputModifiers::default();
    for key in keys {
        match key {
            "Control" | "Ctrl" => flags.control = true,
            "Alt" => flags.alt = true,
            "Meta" | "Command" => flags.meta = true,
            "Shift" => flags.shift = true,
            _ => {}
        }
    }
    flags
}

// The page supplies geometry only. Text, keys and buttons come from validated arguments.
pub(super) fn prepare(command: Command, args: &Value, result: &Value) -> Option<Input> {
    use NativeInput::*;
    let number = |field: &str| result[field].as_f64();
    match command {
        Command::Type => Some(Input::Text(args["text"].as_str()?.into())),
        Command::Keypress => {
            let mut parts = args["key"].as_str()?.split('+');
            let raw = parts.next_back()?;
            let modifiers = modifiers(parts);
            let key = match raw {
                "" => "+".into(),
                "Space" => " ".into(),
                s if modifiers.shift && s.chars().count() == 1 => s.to_uppercase(),
                s => s.into(),
            };
            Some(Input::Events(vec![Key { key, modifiers }]))
        }
        Command::Click | Command::Hover => {
            let (x, y) = (number("x")?, number("y")?);
            let modifiers = modifiers(
                args["modifiers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str),
            );
            let button = match args["button"].as_str() {
                Some("middle") => MouseButton::Middle,
                Some("right") => MouseButton::Right,
                _ => MouseButton::Left,
            };
            let mut events = vec![MouseMove {
                x,
                y,
                pressed: None,
                modifiers,
            }];
            if command == Command::Click {
                for click_count in 1..=if args["doubleClick"] == true { 2 } else { 1 } {
                    events.push(MouseDown {
                        x,
                        y,
                        button,
                        click_count,
                        modifiers,
                    });
                    events.push(MouseUp {
                        x,
                        y,
                        button,
                        click_count,
                        modifiers,
                    });
                }
            }
            Some(Input::Events(events))
        }
        Command::Drag => {
            let (x, y) = (number("sourceX")?, number("sourceY")?);
            let (tx, ty) = (number("targetX")?, number("targetY")?);
            let modifiers = InputModifiers::default();
            let button = MouseButton::Left;
            Some(Input::Events(vec![
                MouseMove {
                    x,
                    y,
                    pressed: None,
                    modifiers,
                },
                MouseDown {
                    x,
                    y,
                    button,
                    click_count: 1,
                    modifiers,
                },
                MouseMove {
                    x: x.midpoint(tx),
                    y: y.midpoint(ty),
                    pressed: Some(button),
                    modifiers,
                },
                MouseMove {
                    x: tx,
                    y: ty,
                    pressed: Some(button),
                    modifiers,
                },
                MouseUp {
                    x: tx,
                    y: ty,
                    button,
                    click_count: 1,
                    modifiers,
                },
            ]))
        }
        _ => None,
    }
}
