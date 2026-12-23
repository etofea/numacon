use axum::http::status;
use axum::routing::options;
use chrono::Utc;
use serde::Serialize;
use sqlx::pool;
use sqlx::{sqlite::SqlitePoolOptions, FromRow, SqlitePool};
use std::slice::Chunks;
use std::{fs, result};
use std::path::{Path, PathBuf};
use crate::chunker::Chunk;
use crate::embedding;
use crate::pdf_to_md::PageText;

// document登録の構造体
#[derive(Serialize, FromRow, Clone, Debug)]
pub struct DocRecord {
    pub id: i64,
    pub title: String,
    pub category: String,
    pub content: Option<String>,
    pub file_name: Option<String>,
    pub schedule: Option<String>,
    pub publish: Option<String>,
    pub status: String,
    pub error_message: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// 状態監視
pub enum DocStatus {
    Pending,
    Processing,
    Done,
    Failed,
}

impl DocStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            DocStatus::Pending => "pending",
            DocStatus::Processing => "processing",
            DocStatus::Done => "done",
            DocStatus::Failed => "failed",
        }
    }
}

// initialize database
pub async fn init_db(database_url: &str) -> Result<SqlitePool, sqlx::Error> {
    
    if let Some(path_str) = database_url.strip_prefix("sqlite:") {
        if let Some(parent) = Path::new(path_str).parent() {
            let _ = fs::create_dir_all(parent);
        }
    }

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(database_url.trim_start_matches("sqlite:"))
                .create_if_missing(true)
                .foreign_keys(true), //FIXME 接続オプションの変更後の影響？
        )
        .await?;

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await?;

    println!("initialized SQLite database: {}", database_url);
    Ok(pool)
    
}


pub async fn update_doc_status(
    pool: &SqlitePool,
    doc_id: i64,
    status: DocStatus,
    error_message: Option<&str>, // error message格納
) -> Result<bool, sqlx::Error> {
    let err_msg = match status {
        DocStatus::Failed => error_message, // DocStatusがfailedの時にerror_messageに格納
        DocStatus::Pending | DocStatus::Processing | DocStatus::Done => None,
    };

    let result = sqlx::query(
        r#"
        UPDATE documents
        SET status = ?, error_message = ?
        WHERE id = ?
        "#,
    )
    .bind(status.as_str())
    .bind(err_msg)
    .bind(doc_id)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() > 0)
}

//
pub async fn insert_chunks(
    pool: &SqlitePool,
    document_id: i64,
    chunks: &[Chunk],
    embedding_model: &str,
) -> Result<Vec<i64>, sqlx::Error>{
    if chunks.is_empty() {
        return Ok(Vec::new());
    }

    let mut tx = pool.begin().await?;
    let mut ids = Vec::with_capacity(chunks.len());

    for chunk in chunks {
        let seq = i64::try_from(chunk.seq).map_err(|_| {
            sqlx::Error::Protocol(format!("chunk seq overflows i64: {}", chunk.seq))
        })?;
        let page = chunk.page.map(i64::from);

        let result = sqlx::query(
            r#"
            INSERT INTO chunks (document_id, seq, text, page, heading, embedding_model)
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(document_id)
        .bind(seq)
        .bind(&chunk.text)
        .bind(page)
        .bind(&chunk.heading)
        .bind(embedding_model)
        .execute(&mut *tx)
        .await?;

        let id = result.last_insert_rowid();
        if id < 0 {
            return Err(sqlx::Error::Protocol(format!(
                "negative chunk_id generated: {}",
                id
            )));
        }
        ids.push(id);
    }
    tx.commit().await?;
    Ok(ids)
}

// documentを読み込んでidを返却
pub async fn insert_doc(
    pool: &SqlitePool,
    title: &str,
    category: &str,
    content: Option<&str>,
    file_name: Option<&str>,
    schedule: &str,
    publish: &str,
) -> Result<i64, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339(); // 日時の登録

    let result = sqlx::query(
        r#"
        INSERT INTO documents (title, category, content, file_name, schedule, publish, status, created_at)
        VALUES (?, ?, ?, ?, ?, ?, 'pending', ?)
        "#,
    )
    .bind(title)
    .bind(category)
    .bind(content)
    .bind(file_name)
    .bind(schedule)
    .bind(publish)
    .bind(now)
    .execute(pool)
    .await?;

    println!("schedule: {}", schedule);

    Ok(result.last_insert_rowid()) // 採番されたIDを返す
    
}

pub async fn get_all_docs(pool: &SqlitePool) -> Result<Vec<DocRecord>, sqlx::Error> {
    let docs = sqlx::query_as::<_, DocRecord>(
        r#"
        SELECT id, title, category, content, file_name, schedule, publish, status, error_message, created_at
        FROM documents
        ORDER BY id DESC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(docs)
}

pub async fn delete_doc(pool: &SqlitePool, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM documents WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    Ok(result.rows_affected() > 0)
}


pub fn doc_pdf_path(data_dir: &str, doc_id: i64) -> PathBuf {
    Path::new(data_dir).join("pdfs").join(format!("{doc_id}.pdf"))
}