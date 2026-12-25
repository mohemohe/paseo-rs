//! Questions to the person at the terminal.
use std::io::{self, BufRead, BufReader, IsTerminal as _};

use crate::home::GlobalOptions;

pub struct Prompts(Box<dyn BufRead + Send>);

/// Whether a person can answer.
pub fn can_ask(global: &GlobalOptions) -> bool {
    !global.output.structured() && io::stdin().is_terminal() && io::stdout().is_terminal()
}

/// Every answer is `None` when the input ended instead.
impl Prompts {
    pub fn terminal() -> Self {
        Self(Box::new(BufReader::new(io::stdin())))
    }

    #[cfg(test)]
    pub fn answering(lines: &'static str) -> Self {
        Self(Box::new(lines.as_bytes()))
    }

    fn line(&mut self, question: &str) -> Option<String> {
        eprint!("{question}");
        let mut line = String::new();
        let read = self.0.read_line(&mut line);
        if !line.ends_with('\n') {
            eprintln!();
        }
        read.is_ok_and(|read| read > 0)
            .then(|| line.trim_end_matches(['\r', '\n']).to_owned())
    }

    pub fn confirm(&mut self, message: &str, default: bool) -> Option<bool> {
        let choices = if default { "[Y/n]" } else { "[y/N]" };
        loop {
            let answer = self.line(&format!("{message} {choices} "))?;
            match answer.trim().to_ascii_lowercase().as_str() {
                "" => return Some(default),
                "y" | "yes" => return Some(true),
                "n" | "no" => return Some(false),
                _ => {}
            }
        }
    }

    /// Asks again while `invalid` tells why an answer is.
    pub fn text(
        &mut self,
        message: &str,
        default: Option<&str>,
        invalid: impl Fn(&str) -> Option<String>,
    ) -> Option<String> {
        let shown = default.map(|default| format!(" [{default}]"));
        let question = format!("{message}{}: ", shown.unwrap_or_default());
        loop {
            let mut answer = self.line(&question)?;
            if let Some(default) = default.filter(|_| answer.is_empty()) {
                answer = default.to_owned();
            }
            match invalid(&answer) {
                Some(reason) => eprintln!("{reason}"),
                None => return Some(answer),
            }
        }
    }

    /// Returns the index of the option.
    pub fn select<T: AsRef<str>>(
        &mut self,
        message: &str,
        options: &[T],
        default: Option<usize>,
    ) -> Option<usize> {
        eprintln!("{message}");
        for (index, option) in options.iter().enumerate() {
            eprintln!("  {}) {}", index + 1, option.as_ref());
        }
        let default = default.map(|index| (index + 1).to_string());
        let find = |answer: &str| {
            let number = answer.trim().parse::<usize>().ok();
            let numbered = number.and_then(|number| number.checked_sub(1));
            numbered
                .filter(|index| *index < options.len())
                .or_else(|| options.iter().position(|option| option.as_ref() == answer))
        };
        let question = format!("Choose 1-{}", options.len());
        let answer = self.text(&question, default.as_deref(), |answer| {
            find(answer)
                .is_none()
                .then(|| "Enter one of the numbers".to_owned())
        })?;
        find(&answer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_asked_until_the_answer_fits() {
        let mut prompts = Prompts::answering("maybe\nyes\n\n9\nb\n\n \nleft\n");
        assert_eq!(prompts.confirm("Go?", false), Some(true));
        assert_eq!(prompts.confirm("Go?", true), Some(true));
        assert_eq!(prompts.select("Which?", &["a", "b"], None), Some(1));
        assert_eq!(prompts.select("Which?", &["a", "b"], Some(0)), Some(0));
        let blank = |answer: &str| answer.trim().is_empty().then(|| "Required".to_owned());
        assert_eq!(prompts.text("Where?", None, blank).as_deref(), Some("left"));
        assert_eq!(prompts.text("Where?", Some("here"), blank), None);
    }
}
