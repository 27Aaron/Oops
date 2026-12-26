#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SlashCommandSpec {
    pub(crate) name: &'static str,
    pub(crate) args_hint: &'static str,
    pub(crate) description: &'static str,
    pub(crate) takes_arg: bool,
}

pub(crate) const TUI_SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec {
        name: "/help",
        args_hint: "",
        description: "Show keybindings and slash commands",
        takes_arg: false,
    },
    SlashCommandSpec {
        name: "/mode",
        args_hint: "<default|auto-edit|yolo>",
        description: "Switch permission mode",
        takes_arg: true,
    },
    SlashCommandSpec {
        name: "/tree",
        args_hint: "",
        description: "Browse session branches and fork",
        takes_arg: false,
    },
    SlashCommandSpec {
        name: "/fork",
        args_hint: "<entry_id>",
        description: "Switch branch head to a node",
        takes_arg: true,
    },
    SlashCommandSpec {
        name: "/compact",
        args_hint: "",
        description: "Compact conversation context",
        takes_arg: false,
    },
    SlashCommandSpec {
        name: "/thinking",
        args_hint: "",
        description: "Toggle reasoning display (Ctrl+T)",
        takes_arg: false,
    },
    SlashCommandSpec {
        name: "/tools",
        args_hint: "",
        description: "Toggle tool output expansion (Ctrl+O)",
        takes_arg: false,
    },
    SlashCommandSpec {
        name: "/steer",
        args_hint: "<message>",
        description: "Interrupt active turn with guidance",
        takes_arg: true,
    },
    SlashCommandSpec {
        name: "/clear",
        args_hint: "",
        description: "Clear transcript view",
        takes_arg: false,
    },
    SlashCommandSpec {
        name: "/quit",
        args_hint: "",
        description: "Exit oops",
        takes_arg: false,
    },
];

const MODE_CHOICES: &[(&str, &str)] = &[
    ("default", "Ask before file edits and shell commands"),
    ("auto-edit", "Auto-allow file edits, ask before shell"),
    ("yolo", "Auto-allow all workspace tools"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PaletteCandidate {
    pub(crate) label: String,
    pub(crate) description: String,
    pub(crate) completion_text: String,
    pub(crate) submit_immediately: bool,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct SlashPalette {
    pub(crate) selected: usize,
    dismissed: bool,
}

impl SlashPalette {
    pub(crate) fn reset(&mut self) {
        self.selected = 0;
        self.dismissed = false;
    }

    pub(crate) fn dismiss(&mut self) {
        self.dismissed = true;
    }

    pub(crate) fn is_visible(&self, input: &str) -> bool {
        !self.dismissed && !self.candidates(input).is_empty()
    }

    pub(crate) fn candidates(&self, input: &str) -> Vec<PaletteCandidate> {
        if self.dismissed || input.contains('\n') {
            return Vec::new();
        }
        let trimmed_start = input.trim_start();
        if !trimmed_start.starts_with('/') {
            return Vec::new();
        }

        // 支持 `/mode <arg>` 的二级参数补全。
        if let Some(rest) = trimmed_start.strip_prefix("/mode ") {
            let query = rest.trim().to_ascii_lowercase();
            return MODE_CHOICES
                .iter()
                .filter(|(mode, _)| mode.starts_with(&query))
                .map(|(mode, desc)| PaletteCandidate {
                    label: format!("/mode {mode}"),
                    description: (*desc).to_owned(),
                    completion_text: format!("/mode {mode}"),
                    submit_immediately: true,
                })
                .collect();
        }

        // 输入含空格或第二个斜杠（如 Unix 绝对路径 `/Users/...`）时关闭命令面板。
        if trimmed_start.contains(char::is_whitespace) || trimmed_start[1..].contains('/') {
            return Vec::new();
        }

        let query = trimmed_start.to_ascii_lowercase();
        let mut prefix_matches = Vec::new();
        let mut substring_matches = Vec::new();

        for spec in TUI_SLASH_COMMANDS {
            let candidate = PaletteCandidate {
                label: if spec.args_hint.is_empty() {
                    spec.name.to_owned()
                } else {
                    format!("{} {}", spec.name, spec.args_hint)
                },
                description: spec.description.to_owned(),
                completion_text: if spec.takes_arg {
                    format!("{} ", spec.name)
                } else {
                    spec.name.to_owned()
                },
                submit_immediately: !spec.takes_arg,
            };
            if spec.name.starts_with(&query) {
                prefix_matches.push(candidate);
            } else if spec.name.contains(&query[1..]) {
                substring_matches.push(candidate);
            }
        }

        prefix_matches.extend(substring_matches);
        prefix_matches
    }

    pub(crate) fn sync_selection(&mut self, input: &str) {
        let len = self.candidates(input).len();
        if len == 0 {
            self.selected = 0;
        } else if self.selected >= len {
            self.selected = len - 1;
        }
    }

    pub(crate) fn move_selection(&mut self, input: &str, delta: isize) {
        let len = self.candidates(input).len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let next = (self.selected as isize + delta).rem_euclid(len as isize);
        self.selected = next as usize;
    }

    pub(crate) fn selected_candidate(&self, input: &str) -> Option<PaletteCandidate> {
        let items = self.candidates(input);
        items.get(self.selected).or_else(|| items.first()).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_commands_supports_mode_arg_completion_and_ignores_unix_paths() {
        let mut palette = SlashPalette::default();
        assert_eq!(palette.candidates("/").len(), TUI_SLASH_COMMANDS.len());
        assert_eq!(
            palette
                .candidates("/tr")
                .into_iter()
                .map(|c| c.completion_text)
                .collect::<Vec<_>>(),
            vec!["/tree"]
        );

        let mode_items = palette.candidates("/mode a");
        assert_eq!(mode_items.len(), 1);
        assert_eq!(mode_items[0].completion_text, "/mode auto-edit");
        assert!(mode_items[0].submit_immediately);

        assert!(palette.candidates("/Users/aaron/file.rs").is_empty());
        assert!(palette.candidates("hello /tree").is_empty());

        palette.move_selection("/", -1);
        assert_eq!(palette.selected, TUI_SLASH_COMMANDS.len() - 1);
        palette.dismiss();
        assert!(!palette.is_visible("/"));
    }
}
