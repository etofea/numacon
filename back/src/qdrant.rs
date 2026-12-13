// Qdrantってなんて読むん？
// document_idとchunk_idはi64じゃないと死
// 接続先の設定はclient()の QDRANT_URL で設定
#![allow(dead_code)]

use anyhow::{anyhow, bail, Context, Result};
use qdrant_client::qdrant::{
    CollectionExistsRequest, Condition, CreateCollectionBuilder, DeletePointsBuilder, Distance,
    Filter, PointStruct, QueryPointsBuilder, UpsertPointsBuilder, VectorParamsBuilder,
};
use qdrant_client::{Payload, Qdrant};
use serde_json::json;

use crate::chunker::Chunk;
use crate::embedding::{DIMENSIONS, MODEL};


pub const COLLECTION: &str = "chunks_bge_m3";

///URL
const DEFAULT_URL: &str = "http://localhost:6334";

/// 1 回の upsert で送る点の数
const UPSERT_BATCH: usize = 64;



/// 登録する 1 チャンク分のデータchunker::Chunk → ChunkPoint::from_chunk で作られる
pub struct ChunkPoint {
    pub chunk_id: i64,
    pub document_id: i64,
    pub seq: usize,
    pub page: Option<u32>,
    pub heading: Option<String>,
    pub text: String,
    pub vector: Vec<f32>,
}

/// Chunkerが作ったチャンクとベクトルをQdrantに保存できる形に変換する
impl ChunkPoint {
    /// vector は、同じ Chunk の embedding_input() を embed したもの（embedding::embed_chunks）
    /// embed : 文章をベクトル化する
    pub fn from_chunk(chunk_id: i64, document_id: i64, chunk: &Chunk, vector: Vec<f32>) -> Self {
        ChunkPoint {         // Qdrantに保存できるやつ
            chunk_id,
            document_id,
            seq: chunk.seq,
            page: chunk.page,
            heading: chunk.heading.clone(),
            text: chunk.text.clone(),
            vector,
        }
    }
}

/// 1件分の検索結果を入れとく構造体　←こうぞう...?
#[derive(Debug, Clone)]
pub struct SearchHit {
    pub chunk_id: i64,
    pub score: f32,
    pub document_id: i64,
    pub page: Option<u32>,
    pub heading: Option<String>,
    pub text: String,
}

/// 環境変数 QDRANT_URLに接続するクライアントを作る
/// 接続は最初のリクエスト時に行われる
pub fn client() -> Result<Qdrant> {
    let url = std::env::var("QDRANT_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    Qdrant::from_url(&url)
        .build()
        .with_context(|| format!("Qdrant クライアントを作れませんでした: {url}"))
}

/// コレクションが無ければ作る（1024 次元 / Cosine）
pub async fn ensure_collection(client: &Qdrant) -> Result<()> {
    let exists = client
        .collection_exists(CollectionExistsRequest {
            collection_name: COLLECTION.to_string(),
        })
        .await
        .context("Qdrant に接続できません")?;
    if exists {
        return Ok(());
    }
    client
        .create_collection(
            CreateCollectionBuilder::new(COLLECTION)
                .vectors_config(VectorParamsBuilder::new(DIMENSIONS as u64, Distance::Cosine)),
        )
        .await
        .context("コレクションを作れませんでした")?;
    Ok(())
}

/// チャンクをQdrantに登録する　同じ chunk_id は上書き
pub async fn upsert_chunks(client: &Qdrant, chunks: &[ChunkPoint]) -> Result<()> {
    validate(chunks)?;

    for batch in chunks.chunks(UPSERT_BATCH) {
        let mut points = Vec::with_capacity(batch.len());
        for c in batch {
            let point_id = to_point_id(c.chunk_id)?;
            let payload: Payload = json!({
                "document_id": c.document_id,
                "seq": c.seq, // sequence(順番)
                "page": c.page,
                "heading": c.heading,
                "text": c.text,
                "embedding_model": MODEL,
            })
            .try_into()
            .map_err(|e| anyhow!("payload を作れませんでした: {e:?}"))?;
            points.push(PointStruct::new(point_id, c.vector.clone(), payload));
        }
        client
            .upsert_points(UpsertPointsBuilder::new(COLLECTION, points).wait(true))
            .await
            .context("Qdrant への登録に失敗しました")?;
    }
    Ok(())
}

/// くどらんとで類似度検索する、よ
pub async fn search(client: &Qdrant, vector: Vec<f32>, limit: u64) -> Result<Vec<SearchHit>> {
    if vector.len() != DIMENSIONS {
        bail!("検索ベクトルの次元が {} です（{DIMENSIONS} のはず）", vector.len());
    }
    let res = client
        .query(
            QueryPointsBuilder::new(COLLECTION)
                .query(vector)
                .limit(limit)
                .with_payload(true),
        )
        .await
        .context("Qdrant の検索に失敗しました")?;

    let mut hits = Vec::with_capacity(res.result.len());
    for p in res.result {
        let chunk_id = match p.id.as_ref().and_then(|id| id.point_id_options.as_ref()) {
            Some(qdrant_client::qdrant::point_id::PointIdOptions::Num(n)) => i64::try_from(*n)
                .map_err(|_| anyhow!("point id {n} が i64 に収まりません"))?,
            _ => bail!("数値でない point id が返りました"),
        };
        let document_id = p
            .payload
            .get("document_id")
            .and_then(|v| v.as_integer())
            .context("payload に document_id がありません")?;
        let text_of = |key: &str| p.payload.get(key).and_then(|v| v.as_str()).cloned();
        hits.push(SearchHit {
            chunk_id,
            score: p.score,
            document_id,
            page: p
                .payload
                .get("page")
                .and_then(|v| v.as_integer())
                .and_then(|n| u32::try_from(n).ok()),
            heading: text_of("heading"),
            text: text_of("text").unwrap_or_default(),
        });
    }
    Ok(hits)
}

/// 文書に属するチャンクのベクトルをすべて削除する。 データ削除やね
pub async fn delete_document(client: &Qdrant, document_id: i64) -> Result<()> {
    client
        .delete_points(
            DeletePointsBuilder::new(COLLECTION)
                .points(Filter::must([Condition::matches("document_id", document_id)]))
                .wait(true),
        )
        .await
        .context("Qdrant からの削除に失敗しました")?;
    Ok(())
}

/// chunk_id（i64）を Qdrant の point id（u64）に変換する。負の値は受け付けない。
fn to_point_id(chunk_id: i64) -> Result<u64> {
    u64::try_from(chunk_id).map_err(|_| anyhow!("chunk_id が負の値です: {chunk_id}"))
}

/// 通信する前に入力チェック
fn validate(chunks: &[ChunkPoint]) -> Result<()> {
    for c in chunks {
        to_point_id(c.chunk_id)?;
        if c.vector.len() != DIMENSIONS {
            bail!(
                "チャンク {} のベクトルの次元が {} です（{DIMENSIONS} のはず）",
                c.chunk_id,
                c.vector.len()
            );
        }
    }
    Ok(())
}



///デバッグ用のやつだ、よ.
///pdf読み込んで質問して検索→結果の表示まではやった
///読み込んだpdf・mdは一回ごとに削除してる
#[cfg(test)]
mod tests {
    use super::*;

    fn point(chunk_id: i64, dim: usize) -> ChunkPoint {
        ChunkPoint {
            chunk_id,
            document_id: 1,
            seq: 0,
            page: None,
            heading: None,
            text: "t".into(),
            vector: vec![0.0; dim],
        }
    }

    #[test]
    fn validate_accepts_correct_dimension() {
        assert!(validate(&[point(1, DIMENSIONS)]).is_ok());
    }

    #[test]
    fn validate_rejects_wrong_dimension() {
        assert!(validate(&[point(1, DIMENSIONS), point(2, 768)]).is_err());
    }

    #[test]
    fn validate_rejects_negative_chunk_id() {
        assert!(validate(&[point(-1, DIMENSIONS)]).is_err());
    }

    #[test]
    fn from_chunk_copies_chunker_fields() {
        let chunk = Chunk {
            seq: 4,
            heading: Some("児童手当".into()),
            page: Some(2),
            text: "本文です。".into(),
        };
        let p = ChunkPoint::from_chunk(10, 3, &chunk, vec![0.0; DIMENSIONS]);
        assert_eq!(p.chunk_id, 10);
        assert_eq!(p.document_id, 3);
        assert_eq!(p.seq, 4);
        assert_eq!(p.page, Some(2));
        assert_eq!(p.heading.as_deref(), Some("児童手当"));
        assert_eq!(p.text, "本文です。");
    }

    ///デバックのコマンドだ、よ(篠澤 広)
    /// chunker → embed_chunks → ChunkPoint → Qdrant → 検索 → 削除、を通して確認する、よ
    /// 実行: cargo test qdrant_real -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn qdrant_real_roundtrip() {
        use crate::chunker;
        use crate::embedding::{embed, embed_chunks};

        const TEST_CHUNK_ID: i64 = 9_000_000_001;
        const TEST_DOC_ID: i64 = 9_000_000_001;

        let client = client().unwrap();
        ensure_collection(&client).await.unwrap();
        ensure_collection(&client).await.unwrap(); // 2 回呼んでも失敗しない

        // 本番と同じ経路: Markdown → チャンク → 見出し付きでベクトル化
        let chunks = chunker::split("# 児童手当\n\n児童手当は、役場の窓口で申請できます。");
        assert_eq!(chunks.len(), 1);
        let vecs = embed_chunks(&chunks).await.unwrap();

        let point = ChunkPoint::from_chunk(TEST_CHUNK_ID, TEST_DOC_ID, &chunks[0], vecs[0].clone());
        upsert_chunks(&client, &[point]).await.unwrap();

        let q = embed(&["児童手当の申請方法は？".to_string()]).await.unwrap();
        let hits = search(&client, q[0].clone(), 5).await.unwrap();
        println!("hits: {hits:#?}");
        let mine = hits
            .iter()
            .find(|h| h.chunk_id == TEST_CHUNK_ID)
            .expect("登録したチャンクが検索で見つかりません");
        assert_eq!(mine.document_id, TEST_DOC_ID);
        assert_eq!(mine.heading.as_deref(), Some("児童手当"));
        assert_eq!(mine.page, None);
        assert_eq!(mine.text, chunks[0].text);

        // 同じ chunk_id でもう一度 upsert すると、増えずに上書きされる
        let mut updated = ChunkPoint::from_chunk(TEST_CHUNK_ID, TEST_DOC_ID, &chunks[0], vecs[0].clone());
        updated.text = "児童手当は、役場の窓口とオンラインで申請できます。".into();
        upsert_chunks(&client, &[updated]).await.unwrap();
        let hits = search(&client, q[0].clone(), 5).await.unwrap();
        let mine: Vec<_> = hits.iter().filter(|h| h.chunk_id == TEST_CHUNK_ID).collect();
        assert_eq!(mine.len(), 1, "同じ chunk_id が二重に登録されています");
        assert_eq!(mine[0].text, "児童手当は、役場の窓口とオンラインで申請できます。");

        delete_document(&client, TEST_DOC_ID).await.unwrap();
        let after = search(&client, q[0].clone(), 5).await.unwrap();
        assert!(
            after.iter().all(|h| h.chunk_id != TEST_CHUNK_ID),
            "削除後も残っています"
        );
    }

    ///   デバッグで設定する用のコマンド
    ///   $env:TEST_PDF = "C:\path\to\file.pdf"
    ///   $env:TEST_QUESTION = "知りたいこと"
    ///   $env:TEST_NOANSWER_QUESTION = "答えの無い質問"(例：ある人が適正体重になるにはどうすればいいか)
    ///   $env:SEARCH_SCORE_THD = "0.4"               # 省略可（main.rs と同じく、省略すると 0.4）
    ///   $env:TEST_MAX_CHUNKS = "20"                 # 省略可（CPU だと 1 チャンク約 3 秒かかるので上限を付ける）
    ///   cargo test qdrant_real_pdf -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn qdrant_real_pdf() {
        use crate::chunker;
        use crate::embedding::{embed, embed_chunks};
        use crate::pdf_to_md::DoclingClient;
        use crate::{rag, sqlite};
        use std::time::Instant;

        // 本物の資料（id は 1, 2, ...）とぶつからない番号を使う
        const TEST_DOC_ID: i64 = 9_000_000_002;
        const BASE_CHUNK_ID: i64 = 9_000_100_000;

        let path = std::env::var("TEST_PDF")
            .expect("環境変数 TEST_PDF に PDF のパスを入れてください");
        let max_chunks: usize = std::env::var("TEST_MAX_CHUNKS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let preview = |s: &str, n: usize| s.chars().take(n).collect::<String>().replace('\n', " ");

        // 1. PDF → Markdown（docling。docker compose --profile ai up -d docling で起動しておく）
        let docling = DoclingClient::from_env().expect("docling クライアントを作れませんでした");
        let t = Instant::now();
        let conv = docling
            .convert_pdf_file(std::path::Path::new(&path))
            .await
            .expect("PDF の変換に失敗しました（docling は起動していますか？）");
        println!(
            "[1] Markdown: {} 文字 / {} ページ ({:.1} 秒) / needs_ocr = {}",
            conv.markdown.chars().count(),
            conv.pages.len(),
            t.elapsed().as_secs_f32(),
            conv.needs_ocr
        );
        println!("    冒頭: {}", preview(&conv.markdown, 200));
        // pdf_to_md は、文字が取れない PDF でもエラーにせず needs_ocr = true で返す
        assert!(
            !conv.needs_ocr,
            "文字がほとんど取れませんでした（スキャンした画像の PDF の可能性。OCR は使わない設定です）"
        );
        let md = conv.markdown;

        // 2. Markdown → チャンク
        let mut chunks = chunker::split(&md);
        println!("[2] チャンク: {} 件", chunks.len());
        for c in chunks.iter().take(3) {
            println!(
                "    seq {} / {} 文字 / 見出し {:?} / {}",
                c.seq,
                c.text.chars().count(),
                c.heading,
                preview(&c.text, 60)
            );
        }
        assert!(!chunks.is_empty(), "チャンクが 0 件です");
        if chunks.len() > max_chunks {
            println!("    （時間がかかるため、先頭の {max_chunks} 件だけを使います）");
            chunks.truncate(max_chunks);
        }

        // 3. チャンク → ベクトル
        let t = Instant::now();
        let vecs = embed_chunks(&chunks).await.expect("ベクトル化に失敗");
        println!(
            "[3] ベクトル化: {} 件 ({:.1} 秒)",
            vecs.len(),
            t.elapsed().as_secs_f32()
        );

        // 4. SQLite に資料を1件作り、Qdrant に登録（前回の残りがあれば先に消す）
        //    SQLite は本物の data/numacon.db を汚さないよう、テスト用の一時ファイルを使う。
        //    id を本物とぶつからない番号にしたいので、insert_doc（id は自動採番）ではなく直接 INSERT する。
        let db_path = std::env::temp_dir().join(format!("numacon_test_{}.db", std::process::id()));
        let db = sqlite::init_db(&format!("sqlite:{}", db_path.display()))
            .await
            .expect("テスト用の SQLite を作れませんでした");
        let file_name = std::path::Path::new(&path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("test.pdf")
            .to_string();
        sqlx::query(
            "INSERT INTO documents (id, title, category, file_name, status, created_at) \
             VALUES (?, ?, 'その他', ?, 'done', ?)",
        )
        .bind(TEST_DOC_ID)
        .bind(format!("テスト: {file_name}"))
        .bind(&file_name)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(&db)
        .await
        .expect("テスト用の資料を SQLite に入れられませんでした");

        let client = client().unwrap();
        ensure_collection(&client).await.unwrap();
        delete_document(&client, TEST_DOC_ID).await.unwrap();
        let points: Vec<ChunkPoint> = chunks
            .iter()
            .zip(vecs)
            .enumerate()
            .map(|(i, (c, v))| ChunkPoint::from_chunk(BASE_CHUNK_ID + i as i64, TEST_DOC_ID, c, v))
            .collect();
        upsert_chunks(&client, &points).await.unwrap();
        println!("[4] SQLite に資料 {TEST_DOC_ID} を作成、Qdrant に {} 件登録", points.len());

        // 5. 質問で検索
        let explicit = std::env::var("TEST_QUESTION").ok();
        let question = explicit
            .clone()
            .unwrap_or_else(|| preview(&chunks[0].text, 40));
        println!("[5] 質問: {question}");
        let q = embed(&[question]).await.unwrap();
        let hits = search(&client, q[0].clone(), 3).await.unwrap();
        for (i, h) in hits.iter().enumerate() {
            println!(
                "    {}位 {:.3} 文書{} チャンク{} 見出し{:?} | {}",
                i + 1,
                h.score,
                h.document_id,
                h.chunk_id,
                h.heading,
                preview(&h.text, 60)
            );
        }
        // 質問を指定しなかった場合は「1 つ目のチャンクの冒頭」なので、自分の登録分が上位に来るはず
        if explicit.is_none() {
            assert!(
                hits.iter().any(|h| h.document_id == TEST_DOC_ID),
                "登録したチャンクが上位に出ません"
            );
        }

        // 6. #5 の検索関数（チャットが実際に使う rag::search_relevant_chunks）で検索する。
        //    しきい値は main.rs と同じ決め方（SEARCH_SCORE_THD、未設定なら 0.4）、件数は main.rs の SEARCH_LIMIT。
        let thd: f32 = std::env::var("SEARCH_SCORE_THD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(0.4);
        let noanswer = std::env::var("TEST_NOANSWER_QUESTION")
            .unwrap_or_else(|_| "今日の天気は？".to_string());
        let asked = explicit.clone().unwrap_or_else(|| preview(&chunks[0].text, 40));
        println!("[6] #5 の検索関数（しきい値 {thd} / 最大 {} 件）", crate::SEARCH_LIMIT);
        let mut answer_hits = Vec::new();
        for (label, qtext) in [("答えあり", asked), ("答えなし", noanswer)] {
            let found = rag::search_relevant_chunks(&client, &qtext, thd, crate::SEARCH_LIMIT)
                .await
                .expect("rag::search_relevant_chunks が失敗しました");
            let verdict = if found.is_empty() { "not_found" } else { "回答へ進む" };
            println!("    {label}「{qtext}」→ {} 件 → {verdict}", found.len());
            for (i, h) in found.iter().enumerate() {
                println!(
                    "      {}位 {:.3} 文書{} 見出し{:?} | {}",
                    i + 1,
                    h.score,
                    h.document_id,
                    h.heading,
                    preview(&h.text, 40)
                );
            }
            // しきい値で絞り込めていること、#4 で付けた payload がそのまま読めること
            assert!(found.iter().all(|h| h.score >= thd), "しきい値未満が混ざっています");
            for h in found.iter().filter(|h| h.document_id == TEST_DOC_ID) {
                let src = &chunks[(h.chunk_id - BASE_CHUNK_ID) as usize];
                assert_eq!(h.text, src.text, "登録した本文と検索結果の本文が違います");
                assert_eq!(h.heading, src.heading, "登録した見出しと検索結果の見出しが違います");
            }
            if label == "答えあり" {
                answer_hits = found;
            }
        }

        // 7. 回答の準備（LLM に渡す指示文と、出典）。チャットで検索のあとに通る処理と同じ関数。
        if answer_hits.is_empty() {
            println!("[7] 答えありの質問でも 0 件だったため、回答の準備は確かめられませんでした");
        } else {
            let prompt = rag::build_system_prompt(&answer_hits);
            assert!(!prompt.contains("{{insert ref}}"), "指示文に資料が差し込まれていません");
            assert!(prompt.contains(&answer_hits[0].text), "指示文に 1 位のチャンクの本文がありません");

            let sources = rag::build_sources(&db, &answer_hits).await;
            println!("[7] 指示文 {} 文字 / 出典 {} 件", prompt.chars().count(), sources.len());
            for s in &sources {
                println!("    出典: 資料{} {} / ページ {:?} / {:?}", s.doc_id, s.title, s.page, s.url);
            }
            // 自分の資料が検索に出たなら、SQLite の資料名とファイルの URL が付いた出典になる
            if answer_hits.iter().any(|h| h.document_id == TEST_DOC_ID) {
                let mine = sources
                    .iter()
                    .find(|s| s.doc_id == TEST_DOC_ID)
                    .expect("検索に出た資料が出典に入っていません");
                assert_eq!(mine.title, format!("テスト: {file_name}"));
                assert_eq!(mine.url.as_deref(), Some(format!("/api/docs/{TEST_DOC_ID}/file").as_str()));
            }
        }

        // 8. 掃除（Qdrant のテスト用データと、一時 SQLite ファイル）
        delete_document(&client, TEST_DOC_ID).await.unwrap();
        db.close().await;
        let _ = std::fs::remove_file(&db_path);
        println!("[8] テスト用データを削除しました");
    }
}
