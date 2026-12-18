// SPDX-License-Identifier: GPL-3.0-or-later OR AGPL-3.0-or-later
// Copyright (C) 2026  Red Hat, Inc.

/// Message role used in chat-style conversations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRole {
    System,
    User,
    Assistant,
}

/// A single message in a chat conversation.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub role: MessageRole,
    pub content: String,
}

impl Message {
    pub fn new(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
        }
    }
}

/// Input for one endpoint variant. Raw Patchpal input is never encoded
/// in a chat message: source may contain any marker text or lack a final newline.
#[derive(Debug, Clone, PartialEq)]
pub enum RequestPayload {
    Messages(Vec<Message>),
    Patchpal { patch: String, code: String },
}

// Local Variables:
// rust-format-on-save: t
// End:
