use baybo_model::{Session, TriggerKind, TriggerSource};
use serde::{Deserialize, Serialize, de::IntoDeserializer};

use super::SessionData;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UserFields {}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CronFields<S, I, P> {
    cron_job_id: S,
    origin_session_id: Option<I>,
    #[serde(default)]
    conversation: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_title: Option<S>,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_id: Option<P>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueFields<P, I> {
    project_id: P,
    issue_id: I,
    number: i64,
}

pub(super) fn encode(session: &Session) -> serde_json::Result<String> {
    match &session.trigger {
        TriggerSource::User => SessionData::encode_with(session, UserFields {}),
        TriggerSource::Cron {
            cron_job_id,
            origin_session_id,
            conversation,
            job_title,
            project_id,
        } => SessionData::encode_with(
            session,
            CronFields {
                cron_job_id,
                origin_session_id: origin_session_id.as_ref(),
                conversation: *conversation,
                job_title: job_title.as_ref(),
                project_id: project_id.as_ref(),
            },
        ),
        TriggerSource::Issue {
            project_id,
            issue_id,
            number,
        } => SessionData::encode_with(
            session,
            IssueFields {
                project_id,
                issue_id,
                number: *number,
            },
        ),
    }
}

pub(super) fn decode(kind: &str, json: &str) -> serde_json::Result<SessionData> {
    match TriggerKind::deserialize(kind.into_deserializer())? {
        TriggerKind::User => SessionData::decode_with(json, |UserFields {}| TriggerSource::User),
        TriggerKind::Cron => SessionData::decode_with(
            json,
            |CronFields {
                 cron_job_id,
                 origin_session_id,
                 conversation,
                 job_title,
                 project_id,
             }| TriggerSource::Cron {
                cron_job_id,
                origin_session_id,
                conversation,
                job_title,
                project_id,
            },
        ),
        TriggerKind::Issue => SessionData::decode_with(
            json,
            |IssueFields {
                 project_id,
                 issue_id,
                 number,
             }| TriggerSource::Issue {
                project_id,
                issue_id,
                number,
            },
        ),
        TriggerKind::Spawned => Err(serde::de::Error::custom(
            "spawned sessions inherit their root trigger",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(fields: &str) -> String {
        format!(r#"{{"user":{{"id":"u","channel":"tui"}},"trigger":{fields},"state":{{}}}}"#)
    }

    #[test]
    fn sparse_cron_fields_use_the_domain_defaults() {
        let fields = r#"{"cron_job_id":"j1"}"#;
        let stored = decode("cron", &row(fields)).unwrap();
        let expected: TriggerSource =
            serde_json::from_str(r#"{"kind":"cron","cron_job_id":"j1"}"#).unwrap();
        assert_eq!(stored.trigger, expected);
    }

    #[test]
    fn rejects_invalid_trigger_shapes_and_kinds() {
        for (kind, fields) in [
            ("user", "[]"),
            ("user", r#"{"kind":"user"}"#),
            ("issue", "{}"),
            ("cron", r#"{"cron_job_id":"j1","kind":"user"}"#),
            ("spawned", "{}"),
            ("unknown", "{}"),
        ] {
            assert!(decode(kind, &row(fields)).is_err(), "{kind} {fields}");
        }
    }
}
