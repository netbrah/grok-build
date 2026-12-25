//! Installed script tools for the search-and-replace Unicode-confusable hint.

/// Query tools present on the tool server's `$PATH`, each `Some(name)` when
/// detected; see [`xai_grok_config::shell::is_command_available`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct QueryTools {
    /// Resolved python interpreter (`python3` preferred), if any.
    pub(crate) python: Option<&'static str>,
    /// `sed`, if present.
    pub(crate) sed: Option<&'static str>,
}

impl QueryTools {
    /// Probe `$PATH` for the tools the steer may suggest; resolved once.
    pub(crate) fn detect() -> Self {
        use std::sync::OnceLock;
        use xai_grok_config::shell::is_command_available;
        static DETECTED: OnceLock<QueryTools> = OnceLock::new();
        *DETECTED.get_or_init(|| {
            let present = |name: &'static str| is_command_available(name).then_some(name);
            Self {
                python: present("python3").or_else(|| present("python")),
                sed: present("sed"),
            }
        })
    }

    /// Installed commands that can script an in-place file edit.
    pub(crate) fn edit_tools(self) -> Vec<String> {
        Self::wrap([self.python, self.sed])
    }

    /// Backtick-wrap the tools that are present, dropping absent ones.
    fn wrap(tools: impl IntoIterator<Item = Option<&'static str>>) -> Vec<String> {
        tools
            .into_iter()
            .flatten()
            .map(|t| format!("`{t}`"))
            .collect()
    }
}

/// `" (e.g. `jq` or `python3`)"` for the present tools, or `""` when none were
/// detected — so a steer never names a tool that isn't installed.
pub(crate) fn examples_clause(tools: &[String]) -> String {
    match tools {
        [] => String::new(),
        [a] => format!(" (e.g. {a})"),
        [a, b] => format!(" (e.g. {a} or {b})"),
        [rest @ .., last] => format!(" (e.g. {}, or {last})", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> QueryTools {
        QueryTools {
            python: Some("python3"),
            sed: Some("sed"),
        }
    }

    #[test]
    fn examples_clause_formats_lists() {
        assert_eq!(examples_clause(&[]), "");
        assert_eq!(examples_clause(&["`jq`".into()]), " (e.g. `jq`)");
        assert_eq!(
            examples_clause(&["`jq`".into(), "`python3`".into()]),
            " (e.g. `jq` or `python3`)"
        );
        assert_eq!(
            examples_clause(&["`python3`".into(), "`sed`".into(), "`cut`".into()]),
            " (e.g. `python3`, `sed`, or `cut`)"
        );
    }

    #[test]
    fn tool_sets_membership_and_order() {
        assert_eq!(all().edit_tools(), vec!["`python3`", "`sed`"]);

        let partial = QueryTools {
            python: None,
            sed: Some("sed"),
        };
        assert_eq!(partial.edit_tools(), vec!["`sed`"]);

        let none = QueryTools::default();
        assert!(none.edit_tools().is_empty());
    }
}
