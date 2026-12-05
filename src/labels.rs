use serde::{Deserialize, Serialize};

use crate::{model::Mail, theme::Rgb};

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelField {
    #[default]
    From,
    To,
    Subject,
}

impl LabelField {
    fn values<'a>(self, mail: &'a Mail) -> [&'a str; 2] {
        match self {
            Self::From => [&mail.from, &mail.from_email],
            Self::To => [&mail.to, &mail.to_email],
            Self::Subject => [&mail.subject, ""],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LabelOperator {
    #[default]
    Contains,
    DoesNotContain,
    Equals,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct LabelCondition {
    pub field: LabelField,
    pub operator: LabelOperator,
    pub value: String,
}

impl LabelCondition {
    pub fn matches(&self, mail: &Mail) -> bool {
        let value = self.value.trim();
        if value.is_empty() {
            return false;
        }
        let actual = self.field.values(mail);
        let value = value.to_lowercase();
        match self.operator {
            LabelOperator::Contains => actual
                .iter()
                .any(|actual| actual.to_lowercase().contains(&value)),
            LabelOperator::DoesNotContain => actual
                .iter()
                .all(|actual| !actual.to_lowercase().contains(&value)),
            LabelOperator::Equals => actual
                .iter()
                .any(|actual| actual.eq_ignore_ascii_case(&value)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssignedLabel {
    pub id: u64,
    pub name: String,
    pub color: Rgb,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct CustomLabel {
    pub id: u64,
    pub name: String,
    pub color: Rgb,
    pub conditions: Vec<LabelCondition>,
    pub match_any: bool,
    pub revision: u64,
}

impl Default for CustomLabel {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            color: (109, 74, 255),
            conditions: Vec::new(),
            match_any: false,
            revision: 1,
        }
    }
}

impl CustomLabel {
    pub fn assignment(&self) -> AssignedLabel {
        AssignedLabel {
            id: self.id,
            name: self.name.clone(),
            color: self.color,
        }
    }

    pub fn matches(&self, mail: &Mail) -> bool {
        if self.conditions.is_empty() {
            return false;
        }
        if self.match_any {
            self.conditions
                .iter()
                .any(|condition| condition.matches(mail))
        } else {
            self.conditions
                .iter()
                .all(|condition| condition.matches(mail))
        }
    }

    pub fn rule_matches(&self, other: &Self) -> bool {
        self.conditions == other.conditions && self.match_any == other.match_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{data::MailContentType, model::BodyState};
    use std::sync::Arc;

    fn mail() -> Mail {
        Mail {
            account: 0,
            folder: 0,
            uid: 1,
            unread: true,
            starred: false,
            from: "Alice Example".to_string(),
            from_email: "alice@example.com".to_string(),
            to: String::new(),
            to_email: "team@example.org".to_string(),
            cc_email: String::new(),
            bcc_email: String::new(),
            reply_to: String::new(),
            mailing_list: false,
            unsubscribe_url: None,
            subject: "Weekly report".to_string(),
            preview: String::new(),
            body: BodyState::Loaded {
                content_type: MailContentType::PlainText,
                text: Arc::from(""),
                source: Arc::from(&b""[..]),
            },
            body_cacheable: true,
            attachments: Vec::new(),
            date: String::new(),
            ts: 0,
            message_id: String::new(),
            in_reply_to: String::new(),
            references: Vec::new(),
            removed: false,
            body_cache_stamp: 0,
            custom_label_ids: Default::default(),
            label_rule_revisions: Default::default(),
        }
    }

    #[test]
    fn conditions_match_case_insensitively_and_support_all_or_any() {
        let message = mail();
        let from = LabelCondition {
            field: LabelField::From,
            operator: LabelOperator::Contains,
            value: "ALICE@EXAMPLE.COM".to_string(),
        };
        let subject = LabelCondition {
            field: LabelField::Subject,
            operator: LabelOperator::Equals,
            value: "weekly report".to_string(),
        };
        let label = CustomLabel {
            name: "Work".to_string(),
            conditions: vec![from.clone(), subject.clone()],
            ..CustomLabel::default()
        };

        assert!(label.matches(&message));
        assert!(
            CustomLabel {
                match_any: true,
                conditions: vec![
                    from,
                    LabelCondition {
                        field: LabelField::To,
                        operator: LabelOperator::Contains,
                        value: "missing@example.org".to_string(),
                    }
                ],
                ..label.clone()
            }
            .matches(&message)
        );
        assert!(!CustomLabel::default().matches(&message));
    }

    #[test]
    fn sender_conditions_match_the_display_name() {
        let mut message = mail();
        assert!(
            LabelCondition {
                field: LabelField::From,
                operator: LabelOperator::Contains,
                value: "Alice Example".to_string(),
            }
            .matches(&message)
        );

        message.to = "Bob Example".to_string();
        assert!(
            LabelCondition {
                field: LabelField::To,
                operator: LabelOperator::Contains,
                value: "Bob Example".to_string(),
            }
            .matches(&message)
        );
    }

    #[test]
    fn does_not_contain_does_not_match_an_empty_value() {
        let message = mail();
        assert!(
            !LabelCondition {
                field: LabelField::From,
                operator: LabelOperator::DoesNotContain,
                value: " ".to_string(),
            }
            .matches(&message)
        );
        assert!(
            LabelCondition {
                field: LabelField::To,
                operator: LabelOperator::DoesNotContain,
                value: "missing".to_string(),
            }
            .matches(&message)
        );
    }
}
