//! Workflow emails about requests (`request_notifications`, migration 0063).
//! Same outbox shape as bill notices: queued → sending → settled.
use crate::Tx;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct RequestNotification {
    pub id: Uuid,
    pub request_id: Uuid,
    pub revision: i32,
    pub step_id: String,
    pub kind: String,
    pub person_id: Uuid,
    pub actor: String,
    pub email: String,
    pub reminder: i32,
    pub status: String,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    pub next_attempt_at: DateTime<Utc>,
    pub attempted_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub reason: Option<String>,
}

macro_rules! cols {
    () => {
        "id, request_id, revision, step_id, kind, person_id, actor, email, reminder, status, attempts, created_at, next_attempt_at, attempted_at, finished_at, reason"
    };
}

fn row(r: PgRow) -> RequestNotification {
    RequestNotification {
        id: r.get("id"),
        request_id: r.get("request_id"),
        revision: r.get("revision"),
        step_id: r.get("step_id"),
        kind: r.get("kind"),
        person_id: r.get("person_id"),
        actor: r.get("actor"),
        email: r.get("email"),
        reminder: r.get("reminder"),
        status: r.get("status"),
        attempts: r.get("attempts"),
        created_at: r.get("created_at"),
        next_attempt_at: r.get("next_attempt_at"),
        attempted_at: r.get("attempted_at"),
        finished_at: r.get("finished_at"),
        reason: r.get("reason"),
    }
}

pub async fn request_notification_history(
    tx: &mut Tx,
    request: Uuid,
) -> anyhow::Result<Vec<RequestNotification>> {
    Ok(sqlx::query(concat!(
        "SELECT ",
        cols!(),
        " FROM request_notifications WHERE request_id=$1 ORDER BY created_at DESC, id DESC LIMIT 500"
    ))
    .bind(request)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .map(row)
    .collect())
}

/// The latest notice of one kind to one person on one step of a revision.
pub async fn request_notification_latest(
    tx: &mut Tx,
    request: Uuid,
    revision: i32,
    step: &str,
    kind: &str,
    person: Uuid,
) -> anyhow::Result<Option<RequestNotification>> {
    Ok(sqlx::query(concat!(
        "SELECT ",
        cols!(),
        " FROM request_notifications WHERE request_id=$1 AND revision=$2 AND step_id=$3 AND kind=$4 AND person_id=$5 ORDER BY reminder DESC LIMIT 1"
    ))
    .bind(request)
    .bind(revision)
    .bind(step)
    .bind(kind)
    .bind(person)
    .fetch_optional(&mut **tx)
    .await?
    .map(row))
}

pub async fn request_notification_get(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<RequestNotification>> {
    Ok(sqlx::query(concat!(
        "SELECT ",
        cols!(),
        " FROM request_notifications WHERE id=$1"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .map(row))
}

pub async fn request_notification_lock(
    tx: &mut Tx,
    id: Uuid,
) -> anyhow::Result<Option<RequestNotification>> {
    Ok(sqlx::query(concat!(
        "SELECT ",
        cols!(),
        " FROM request_notifications WHERE id=$1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .map(row))
}

/// False when the same notice (request, revision, step, kind, person,
/// reminder) already exists.
pub async fn insert_request_notification(
    tx: &mut Tx,
    org: Uuid,
    n: &RequestNotification,
) -> anyhow::Result<bool> {
    Ok(sqlx::query("INSERT INTO request_notifications (id,org_id,request_id,revision,step_id,kind,person_id,actor,email,reminder,status,created_at,next_attempt_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'queued',$11,$11) ON CONFLICT DO NOTHING")
        .bind(n.id).bind(org).bind(n.request_id).bind(n.revision).bind(&n.step_id).bind(&n.kind).bind(n.person_id).bind(&n.actor).bind(&n.email).bind(n.reminder).bind(n.created_at)
        .execute(&mut **tx).await?.rows_affected() == 1)
}

pub async fn claim_request_notification(
    tx: &mut Tx,
    id: Uuid,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE request_notifications SET status='sending', attempts=attempts+1, attempted_at=$2, reason=NULL WHERE id=$1")
        .bind(id).bind(now).execute(&mut **tx).await?;
    Ok(())
}

pub async fn finish_request_notification(
    tx: &mut Tx,
    id: Uuid,
    status: &str,
    reason: Option<&str>,
    now: DateTime<Utc>,
    retry: Option<DateTime<Utc>>,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE request_notifications SET status=$2, reason=$3, finished_at=$4, next_attempt_at=COALESCE($5,next_attempt_at) WHERE id=$1")
        .bind(id).bind(status).bind(reason).bind(if retry.is_some() { None } else { Some(now) }).bind(retry)
        .execute(&mut **tx).await?;
    Ok(())
}

pub async fn request_notifications_due(
    tx: &mut Tx,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT id FROM request_notifications WHERE (status='queued' AND next_attempt_at <= $1) OR (status='sending' AND attempted_at <= $1 - interval '5 minutes') ORDER BY next_attempt_at,id LIMIT 50")
        .bind(now).fetch_all(&mut **tx).await?)
}

/// Open requests (submitted or sent back), a page at a time by id.
pub async fn notification_request_page(
    tx: &mut Tx,
    after: Option<Uuid>,
) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar("SELECT id FROM requests WHERE lifecycle IN ('submitted','sent_back') AND ($1::uuid IS NULL OR id > $1) ORDER BY id LIMIT 100")
        .bind(after).fetch_all(&mut **tx).await?)
}
