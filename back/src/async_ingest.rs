use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use qdrant_client::Qdrant;
use sqlx::SqlitePool;

use crate::chunker;
use crate::embedding;
use crate::pdf_to_md::DoclingClient;
use crate::qdrant;
use crate::sqlite::{self, DocStatus};

pub fn spawn_ingest(
    db: SqlitePool,
    qdrant: Arc<Qdrant>,
    doc_id: i64,
    pdf_path: PathBuf,
) {
    tokio::spawn(async move {
        if let Err(e) = sqlite::update_doc_status(&db, doc_id, DocStatus::Processing, None).await {
            eprintln!("failed to update status to processing (doc_id={doc_id}): {e}");
        }

        match process_document(&db, &qdrant, doc_id, &pdf_path).await {
            Ok(()) => {
                if let Err(e) = sqlite::update_doc_status(&db, doc_id, DocStatus::Done, None).await {
                    eprintln!("failed to update status to done (doc_id={doc_id}): {e}");
                }  else {
                    println!("ingest completed! doc_id: {}", doc_id)
                }
            }
            Err(e) => {
                let err_msg = format!("{e:#}");
                eprintln!("ingest failed (doc_id={doc_id}): {err_msg}");
                if let Err(db_err) =
                    sqlite::update_doc_status(&db, doc_id, DocStatus::Failed, Some(&err_msg)).await
                {
                    eprintln!("failed to update status to failed (doc_id={doc_id}): {db_err}");
                }
            }
        }
    });
}

async fn process_document(
    db: &SqlitePool,
    qdrant: &Qdrant,
    doc_id: i64,
    pdf_path: &Path,
) -> Result<()> {
    let client = DoclingClient::from_env().context("failed initialize DoclingClient")?;

    // pdf -> md変換
    let conv = client
        .convert_pdf_file(pdf_path) // pdf to md
        .await
        .context("failed convert pdf to md")?;

    // textの抽出(OCR系はtextract想定のため処理省略) よって、空文章対策
    if conv.needs_ocr {
        anyhow::bail!("text injection failed");
    }

    // chunk分割処理
    let chunks = chunker::split(&conv.markdown); // convに所有権固定でchunk分割の実行
    if chunks.is_empty() {
        anyhow::bail!("generate chunk by text failed");
    }

    // chunk_idの一括保存
    let chunk_ids = sqlite::insert_chunks(db, doc_id, &chunks, embedding::MODEL)
        .await
        .context("failed to savge chunk to sqlite")?;

    // 分割したチャンクのベクトル化
    let vectors = embedding::embed_chunks(&chunks)
        .await
        .context("chukn vectorization failed")?;

    anyhow::ensure!( // chunks.len() != vectors.len()だった場合、ensureがtrue
        chunks.len() == vectors.len(),
        "mismatch the number of chunks({}) and vectors({})",
        chunks.len(),
        vectors.len()
    );

    qdrant::ensure_collection(qdrant)
        .await
        .context("failed to prepare Qdrant correction")?;

    let points: Vec<qdrant::ChunkPoint> = chunk_ids
        .into_iter()
        .zip(chunks.iter())
        .zip(vectors.into_iter())
        .map(|((cid, chunk), vec)| qdrant::ChunkPoint::from_chunk(cid, doc_id, chunk, vec)) // 定義したchunk_ids, chunk, vectorsを((cid, chunk), vec)の組に変換、これをChunkPoint構造体に変換してVec<ChunkPoint>にまとめる。
        .collect();

    // qdrantに登録(upsert)
    qdrant::upsert_chunks(qdrant, &points)
        .await
        .context("failed to regist to Qdrant")?;

    Ok(())
}
