use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::appState;

const MAX_NOTICE_TITLE_CHARS: usize = 100;
const MAX_NOTICE_BODY_CHARS: usize = 2000;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct NoticeRecord {
    pub id: i64,
    #[sqlx(rename = "type")]
    #[serde(rename = "type")]
    pub notice_type: String,
    pub title: String,
    pub body: String,
    pub photo: Option<String>,
    pub publish: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Serialize)]
pub struct NoticeListRes {
    pub notices: Vec<NoticeRecord>,
}

#[derive(Deserialize)]
pub struct NoticePayload {
    #[serde(rename = "type")]
    pub notice_type: String,
    pub title: String,
    pub body: String,
    pub photo: Option<String>,
    pub publish: Option<String>,
}

fn validate_payload(payload: &NoticePayload) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    if payload.notice_type.trim().is_empty()
        || payload.title.trim().is_empty()
        || payload.body.trim().is_empty()
    {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "missing_required_fields",
                    "message": "種類・タイトル・本文は必須です。"
                }
            })),
        ));
    }

    if payload.title.chars().count() > MAX_NOTICE_TITLE_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "title_too_long",
                    "message": format!("タイトルは{}文字以内にしてください。", MAX_NOTICE_TITLE_CHARS)
                }
            })),
        ));
    }

    if payload.body.chars().count() > MAX_NOTICE_BODY_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "body_too_long",
                    "message": format!("本文は{}文字以内にしてください。", MAX_NOTICE_BODY_CHARS)
                }
            })),
        ));
    }

    Ok(())
}

//掲示板一覧の取得
pub async fn list_notices_handler(
    State(state): State<appState>,
) -> Result<Json<NoticeListRes>, StatusCode> {
    let notices = sqlx::query_as::<_, NoticeRecord>(
        r#"
        SELECT id, type, title, body, photo, publish, created_at, updated_at
        FROM notices
        ORDER BY COALESCE(NULLIF(publish, ''), created_at) DESC, id DESC
        "#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| {
        println!("notices fetch error: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(Json(NoticeListRes { notices }))
}

//新規登録
pub async fn create_notice_handler(
    State(state): State<appState>,
    Json(payload): Json<NoticePayload>,
) -> Result<(StatusCode, Json<NoticeRecord>), (StatusCode, Json<serde_json::Value>)> {
    validate_payload(&payload)?;

    let now = Utc::now().to_rfc3339();
    let notice_type = payload.notice_type.trim();
    let title = payload.title.trim();
    let body = payload.body.trim();
    let photo = payload.photo.as_deref().filter(|s| !s.is_empty());
    let publish = payload.publish.as_deref().filter(|s| !s.is_empty());

    let res = sqlx::query(
        r#"
        INSERT INTO notices (type, title, body, photo, publish, created_at, updated_at)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(notice_type)
    .bind(title)
    .bind(body)
    .bind(photo)
    .bind(publish)
    .bind(&now)
    .bind(&now)
    .execute(&state.db)
    .await
    .map_err(|e| {
        println!("notices insert error: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": {
                    "code": "failed_create_notice",
                    "message": "掲示板の登録に失敗しました。"
                }
            })),
        )
    })?;

    let created = NoticeRecord {
        id: res.last_insert_rowid(),
        notice_type: notice_type.to_string(),
        title: title.to_string(),
        body: body.to_string(),
        photo: photo.map(|s| s.to_string()),
        publish: publish.map(|s| s.to_string()),
        created_at: now.clone(),
        updated_at: now,
    };

    Ok((StatusCode::CREATED, Json(created)))
}

//掲示板の更新
pub async fn update_notice_handler(
    State(state): State<appState>,
    Path(id): Path<i64>,
    Json(payload): Json<NoticePayload>,
) -> Result<Json<NoticeRecord>, (StatusCode, Json<serde_json::Value>)> {
    validate_payload(&payload)?;

    let now = Utc::now().to_rfc3339();
    let notice_type = payload.notice_type.trim();
    let title = payload.title.trim();
    let body = payload.body.trim();
    let photo = payload.photo.as_deref().filter(|s| !s.is_empty());
    let publish = payload.publish.as_deref().filter(|s| !s.is_empty());

    let res = sqlx::query(
        r#"
        UPDATE notices
        SET type = ?, title = ?, body = ?, photo = ?, publish = ?, updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(notice_type)
    .bind(title)
    .bind(body)
    .bind(photo)
    .bind(publish)
    .bind(&now)
    .bind(id)
    .execute(&state.db)
    .await
    .map_err(|e| {
        println!("notices update error: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": {
                    "code": "failed_update_notice",
                    "message": "掲示板の更新に失敗しました。"
                }
            })),
        )
    })?;

    if res.rows_affected() == 0 {
        return Err((
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": {
                    "code": "notice_not_found",
                    "message": "対象の掲示板が見つかりませんでした。"
                }
            })),
        ));
    }

    let updated = sqlx::query_as::<_, NoticeRecord>(
        "SELECT id, type, title, body, photo, publish, created_at, updated_at FROM notices WHERE id = ?",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await
    .map_err(|e| {
        println!("notices refetch error: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": {
                    "code": "failed_fetch_notice",
                    "message": "更新後の取得に失敗しました。"
                }
            })),
        )
    })?;

    Ok(Json(updated))
}

//掲示板の削除
pub async fn delete_notice_handler(
    State(state): State<appState>,
    Path(id): Path<i64>,
) -> impl IntoResponse {
    match sqlx::query("DELETE FROM notices WHERE id = ?")
        .bind(id)
        .execute(&state.db)
        .await
    {
        Ok(res) if res.rows_affected() > 0 => {
            println!("delete notice successfully: id {}", id);
            StatusCode::NO_CONTENT
        }
        Ok(_) => {
            println!("notice not found: id {}", id);
            StatusCode::NOT_FOUND
        }
        Err(e) => {
            println!("notices delete error: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}