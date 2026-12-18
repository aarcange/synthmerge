// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2026  Red Hat, Inc.

//! Prompt composition: turn the endpoint context configuration
//! (layout, no_diff, no_training) into the list of chat messages sent
//! to the LLM.
//!
//! `synthllm` only operates on messages: it is this crate's job to
//! assemble them from the prompt, the training example, the git diff
//! and the patch/code payload, honoring the per-endpoint and
//! per-variant context configuration.

use anyhow::Result;
use synthllm::api_client::{Message, MessageRole};
use synthllm::config::{
    EndpointConfig, EndpointContextElement, EndpointContextLayout, EndpointVariants,
};

/// Resolve an optional context field. Validated configs forbid overlap;
/// for directly deserialized configs, keep the endpoint value first.
macro_rules! get_context_field {
    ($endpoint_context:expr, $variant_context:expr, $field:ident, $default:expr) => {{
        let variant_value = $variant_context.as_ref().and_then(|ctx| ctx.$field.clone());
        let endpoint_value = $endpoint_context
            .as_ref()
            .and_then(|context| context.$field.clone());
        endpoint_value.or(variant_value).unwrap_or($default)
    }};
}

/// Bundles the prompt content elements that are composed into chat
/// messages according to the endpoint/variant layout configuration.
pub struct ContextContent<'a> {
    pub prompt: &'a str,
    pub git_diff: Option<&'a str>,
    pub training: &'a str,
    pub patch: &'a str,
    pub code: &'a str,
}

/// Build the chat messages for a single conflict, honoring the
/// endpoint and variant context configuration (layout, no_diff,
/// no_training).
///
/// `content.patch` and `content.code` are the formatted
/// `<|patch|>`/`<|code|>` blocks (markdown fenced) that are always
/// appended to the user message.  `content.git_diff` is the full
/// commit diff, included only when neither `no_diff` disables it nor
/// the layout omits the `Diff` element.
pub fn create_messages(
    endpoint: &EndpointConfig,
    variant: &EndpointVariants,
    content: &ContextContent<'_>,
) -> Result<Vec<Message>> {
    let layout = get_context_field!(
        &endpoint.context,
        &variant.context,
        layout,
        EndpointContextLayout::default()
    );
    let no_diff = get_context_field!(&endpoint.context, &variant.context, no_diff, false);
    let no_training = get_context_field!(&endpoint.context, &variant.context, no_training, false);

    let mut system_message = String::new();
    let mut user_message = String::new();

    let push = |s: &mut String, text: &str, need_newline: &mut bool| {
        if *need_newline {
            s.push_str("\n\n");
        } else {
            *need_newline = true;
        }
        s.push_str(text);
    };

    for (message, context) in [
        (&mut system_message, layout.system_message),
        (&mut user_message, layout.user_message),
    ] {
        let mut need_newline = false;
        for element in context.into_iter() {
            match element {
                EndpointContextElement::Prompt => push(message, content.prompt, &mut need_newline),
                EndpointContextElement::Training => {
                    if !no_training {
                        push(message, content.training, &mut need_newline)
                    }
                }
                EndpointContextElement::Diff => {
                    if !no_diff && let Some(git_diff) = content.git_diff {
                        push(message, git_diff, &mut need_newline)
                    }
                }
            }
        }
        assert!(!message.chars().next().is_some_and(char::is_whitespace));
        assert!(!message.chars().last().is_some_and(char::is_whitespace));
    }

    if !user_message.is_empty() {
        user_message.push_str("\n\n");
    }
    user_message.push_str(content.patch);
    user_message.push_str("\n\n");
    user_message.push_str(content.code);
    user_message.push('\n');

    let messages = vec![
        Message::new(MessageRole::System, system_message),
        Message::new(MessageRole::User, user_message),
    ];

    log::debug!("Chat[0]:\n{}", messages[0].content);
    for (i, msg) in messages.iter().enumerate().skip(1) {
        log::info!("Chat[{}]:\n{}", i, msg.content);
    }

    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_yaml::from_str;

    fn endpoint(yaml: &str) -> EndpointConfig {
        from_str(yaml).unwrap()
    }

    fn variant(yaml: &str) -> EndpointVariants {
        from_str(yaml).unwrap()
    }

    fn messages(endpoint: &EndpointConfig, variant: &EndpointVariants) -> Vec<Message> {
        messages_with(endpoint, variant, Some("DIFF"))
    }

    fn messages_with(
        endpoint: &EndpointConfig,
        variant: &EndpointVariants,
        git_diff: Option<&str>,
    ) -> Vec<Message> {
        create_messages(
            endpoint,
            variant,
            &ContextContent {
                prompt: "PROMPT",
                git_diff,
                training: "TRAINING",
                patch: "PATCH",
                code: "CODE",
            },
        )
        .unwrap()
    }

    #[test]
    fn test_default_layout() {
        let ep = endpoint("name: e\nurl: u\ntype: openai\n");
        let var = variant("{}");
        let msgs = messages(&ep, &var);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, MessageRole::System);
        assert_eq!(msgs[0].content, "TRAINING\n\nDIFF\n\nPROMPT");
        assert_eq!(msgs[1].role, MessageRole::User);
        assert_eq!(msgs[1].content, "PATCH\n\nCODE\n");
    }

    #[test]
    fn test_layout_moves_training_and_diff_to_user() {
        let ep = endpoint(
            r#"
name: e
url: u
type: openai
context:
  layout:
    system_message: [prompt]
    user_message: [training, diff]
"#,
        );
        let var = variant("{}");
        let msgs = messages(&ep, &var);
        assert_eq!(msgs[0].content, "PROMPT");
        assert_eq!(msgs[1].content, "TRAINING\n\nDIFF\n\nPATCH\n\nCODE\n");
    }

    #[test]
    fn test_no_diff_and_no_training() {
        let ep = endpoint(
            r#"
name: e
url: u
type: openai
context:
  no_diff: true
  no_training: true
"#,
        );
        let var = variant("{}");
        let msgs = messages(&ep, &var);
        assert_eq!(msgs[0].content, "PROMPT");
        assert_eq!(msgs[1].content, "PATCH\n\nCODE\n");
    }

    #[test]
    fn test_variant_context_complements_endpoint() {
        let ep = endpoint(
            r#"
name: e
url: u
type: openai
context:
  no_training: true
"#,
        );
        let var = variant(
            r#"
name: v
context:
  no_diff: false
"#,
        );
        let msgs = messages(&ep, &var);
        // Distinct fields may be set on the endpoint and variant;
        // setting the same field on both is rejected by Config.
        assert_eq!(msgs[0].content, "DIFF\n\nPROMPT");
    }

    #[test]
    fn test_no_git_diff() {
        let ep = endpoint("name: e\nurl: u\ntype: openai\n");
        let var = variant("{}");
        let msgs = messages_with(&ep, &var, None);
        assert_eq!(msgs[0].content, "TRAINING\n\nPROMPT");
    }
}

// Local Variables:
// rust-format-on-save: t
// End:
