use uuid::Uuid;

/// Normalized command parsed from any remote chat surface or CLI input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerCommand {
    Jobs,
    Status {
        job_id: Option<Uuid>,
    },
    Logs {
        job_id: Uuid,
    },
    Cancel {
        job_id: Uuid,
    },
    Steer {
        job_id: Uuid,
        message: String,
    },
    Brief,
    Approve {
        approval_id: Uuid,
    },
    Reject {
        approval_id: Uuid,
        reason: Option<String>,
    },
    Prompt {
        text: String,
    },
}

/// Parse slash-prefixed commands or freeform prompts uniformly across all surfaces.
pub fn parse_owner_command(raw: &str) -> Result<OwnerCommand, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty command".into());
    }

    if !trimmed.starts_with('/') {
        return Ok(OwnerCommand::Prompt {
            text: trimmed.to_owned(),
        });
    }

    let mut parts = trimmed.splitn(3, char::is_whitespace);
    let cmd_raw = parts.next().unwrap_or("");
    // Strip optional Telegram `@botname` suffix from slash commands (e.g. `/jobs@my_paw_bot`).
    let cmd = cmd_raw.split('@').next().unwrap_or(cmd_raw);
    let arg1 = parts.next().map(str::trim).filter(|s| !s.is_empty());
    let arg2 = parts.next().map(str::trim).filter(|s| !s.is_empty());

    match cmd {
        "/jobs" => Ok(OwnerCommand::Jobs),
        "/brief" => Ok(OwnerCommand::Brief),
        "/status" => match arg1 {
            Some(id) => Ok(OwnerCommand::Status {
                job_id: Some(parse_uuid_arg("status", id)?),
            }),
            None => Ok(OwnerCommand::Status { job_id: None }),
        },
        "/logs" => {
            let id = arg1.ok_or_else(|| "usage: /logs <job-uuid>".to_owned())?;
            Ok(OwnerCommand::Logs {
                job_id: parse_uuid_arg("logs", id)?,
            })
        }
        "/cancel" => {
            let id = arg1.ok_or_else(|| "usage: /cancel <job-uuid>".to_owned())?;
            Ok(OwnerCommand::Cancel {
                job_id: parse_uuid_arg("cancel", id)?,
            })
        }
        "/steer" => {
            let id = arg1.ok_or_else(|| "usage: /steer <job-uuid> <message>".to_owned())?;
            let message = arg2
                .ok_or_else(|| "usage: /steer <job-uuid> <message>".to_owned())?
                .to_owned();
            Ok(OwnerCommand::Steer {
                job_id: parse_uuid_arg("steer", id)?,
                message,
            })
        }
        "/approve" => {
            let id = arg1.ok_or_else(|| "usage: /approve <approval-uuid>".to_owned())?;
            Ok(OwnerCommand::Approve {
                approval_id: parse_uuid_arg("approve", id)?,
            })
        }
        "/reject" => {
            let id = arg1.ok_or_else(|| "usage: /reject <approval-uuid> [reason]".to_owned())?;
            Ok(OwnerCommand::Reject {
                approval_id: parse_uuid_arg("reject", id)?,
                reason: arg2.map(ToOwned::to_owned),
            })
        }
        other => Err(format!("unknown command `{other}`")),
    }
}

/// Parse compact inline button callback payloads (`approve:<uuid>` / `reject:<uuid>`).
pub fn parse_callback_action(data: &str) -> Result<OwnerCommand, String> {
    let trimmed = data.trim();
    if let Some(id_str) = trimmed.strip_prefix("approve:") {
        return Ok(OwnerCommand::Approve {
            approval_id: parse_uuid_arg("approve", id_str)?,
        });
    }
    if let Some(id_str) = trimmed.strip_prefix("reject:") {
        return Ok(OwnerCommand::Reject {
            approval_id: parse_uuid_arg("reject", id_str)?,
            reason: None,
        });
    }
    Err(format!("unknown callback payload `{trimmed}`"))
}

fn parse_uuid_arg(cmd: &str, raw: &str) -> Result<Uuid, String> {
    Uuid::parse_str(raw).map_err(|_| format!("invalid UUID `{raw}` for /{cmd}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_slash_commands_with_optional_bot_suffix_and_freeform_prompts() {
        assert_eq!(
            parse_owner_command("/jobs").expect("jobs"),
            OwnerCommand::Jobs
        );
        assert_eq!(
            parse_owner_command("/brief@paw_bot").expect("brief"),
            OwnerCommand::Brief
        );
        assert_eq!(
            parse_owner_command("check staging tests").expect("prompt"),
            OwnerCommand::Prompt {
                text: "check staging tests".into()
            }
        );

        let id = Uuid::new_v4();
        assert_eq!(
            parse_owner_command(&format!("/steer {id} skip e2e")).expect("steer"),
            OwnerCommand::Steer {
                job_id: id,
                message: "skip e2e".into()
            }
        );
        assert_eq!(
            parse_callback_action(&format!("approve:{id}")).expect("callback"),
            OwnerCommand::Approve { approval_id: id }
        );
    }
}
