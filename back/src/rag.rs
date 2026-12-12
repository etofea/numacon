//INFO rag.rs: 質問に対して適切な資料を探して、LLMに回答を作成させ、その時に使用した出典をまとめる。

use anyhow::{Context, Result, bail};
use axum::response::sse::Event;
use qdrant_client::Qdrant;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;

use crate::{embedding, qdrant, sqlite};

const SYSTE_PROMPT_TEMP: &str = include_str!("system_prompt.md");
const PLACEHOLDER: &str = "{{insert ref}}";
const OLLAMA_CHAT_TIMEOUT_SECS: u64 = 120;


// sseを採用した時のストリーミングで送信する1tok分のデータ
#[derive(Serialize)]
pub struct ChunkData {
    pub text: String,
}

// 解答の根拠となった資料１件分の情報
#[derive(Serialize)]
pub struct SourceItem {
    pub doc_id: i64,
    pub title: String,
    pub page: Option<u32>,
    pub url: Option<String>,
}

// 根拠資料のリスト
#[derive(Serialize)]
pub struct SourcesData {
    pub sources: Vec<SourceItem>,
}

#[derive(Deserialize)]
struct OllamaStreamChunk {
    message: Option<OllamaChatMessage>,
    #[serde(default)]
    done: bool,
}


// /api/chatから返ってきたjsonを格納
#[derive(Deserialize)]
struct OllamaChatMessage {
    content: String, 
}

// 質問をベクトル化してqdrantを検索し、cosine類似度がscore_thdを超えるものだけを返す
pub async fn search_relevant_chunks(
    qdrant_client: &Qdrant,
    question: &str,
    score_thd: f32,
    limit: u64,
) -> Result<Vec<qdrant::SearchHit>> {
    let vectors = embedding::embed(&[question.to_string()])
        .await
        .context("failed to vectorization.")?;
   let query_vec = vectors
       .into_iter()
       .next()
       .context("null questions vector.")?;
  
       let hits = qdrant::search(qdrant_client, query_vec, limit)
           .await
           .context("くどらんとで！類似度検索に！失敗したよ！！！！")?;

       Ok(
           hits
               .into_iter()
               .filter(|h| h.score >= score_thd)
               .collect()
       )
}

//FIXME
// 検索結果をsystem_prompt.mdを元に、システムプロンプトを作成する
pub fn build_system_prompt(hits: &[qdrant::SearchHit]) -> String {
    let context = hits
        .iter()
        .enumerate() 
        .map(|(i, h)| {
            let heading = h.heading.as_deref().unwrap_or("見出し無い！！！");
            let page = h
                .page
                .map(|p| format!("page.{p}"))
                .unwrap_or_else(|| "unknown page".to_string());
            format!("[Document {}] (Heading: {}, {})\n{}", i + 1, heading, page, h.text)
            // system_prompt.mdのinsert refがxml風のタグなので、中もタグで揃えたらもっと良いかも！？！？！？！？？！？！？！
        })
        .collect::<Vec<_>>()
        .join("\n\n");

    SYSTE_PROMPT_TEMP.replace(PLACEHOLDER, &context)
}

pub async fn stream_chat_answer(
    system_prompt: &str,
    question: &str,
    model: &str,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(OLLAMA_CHAT_TIMEOUT_SECS)) // 120sec timeout
        .build()
        .context("failed connect http clinet")?;

    let url = format!("{}/api/chat", embedding::ollama_url());
    let mut res = client
        .post(&url)
        .json(&json!({
            "model": model,
            "stream": true,
            "think": false,
            "messages": [
                { "role": "system", "content": system_prompt },
                { "role": "user", "content": question }
            ]
        }))
        .send()
        .await
        .with_context(|| format!("failed connect Ollama ({url})"))?;

    if !res.status().is_success() {
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        bail!("recv error by ollama ({status}): {body}");
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = res
        .chunk()
        .await
        .context("failed stream recv by ollama")?
    {
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
            let line = std::str::from_utf8(&line_bytes)
                .context("ollama response is illegal UTF-8 type")?
                .trim();
            if line.is_empty() {
                continue;
            }
            if process_stream_line(line, tx).await? {
                return Ok(());
            }
        }
    }

    Ok(())
}

// OllamaのJSON(ND)一行をパースし、(送信すべきテキスト, done flag)を返す
fn parse_stream_line(line: &str) -> Result<(Option<String>, bool)> {
    let parsed: OllamaStreamChunk = 
        serde_json::from_str(line).context("failed analiyze Ollama stream json.")?;
    let text = parsed
        .message
        .map(|m| m.content)
        .filter(|c| !c.is_empty());
    Ok((text, parsed.done)) // 返却ココネ
}

// ollamaのNDJSON一行をパースして"chunk"イベントとして送る
async fn process_stream_line(
    line: &str,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
) -> Result<bool> {
    let (text, done) = parse_stream_line(line)?;

    if let Some(content) = text {
        let data = serde_json::to_string(&ChunkData { text: content })?;
        if tx
            .send(Ok(Event::default().event("chunk").data(data)))
            .await
        .is_err()
        {
            // 接続断の文章入れたいね
            return Ok(true); // クライアント側が切断した場合はエラーにせず終了する
        }
    }

    Ok(done)
}

//FIXME
// 検索ヒットと、sqliteのdocumentsテーブルから重複のない出典リストを作る <- ???
pub async fn build_sources(
    db: &SqlitePool,
    hits: &[qdrant::SearchHit],
) -> Vec<SourceItem> {
    let docs = sqlite::get_all_docs(db).await.unwrap_or_default();
    let doc_map: HashMap<i64, sqlite::DocRecord> = 
        docs
            .into_iter()
                .map(|d| (d.id, d))
            .collect();


    let mut seen: HashSet<(i64, Option<u32>)> = HashSet::new();
    let mut sources = Vec::new();

    for hit in hits {
        let Ok(doc_id) = hit.document_id.parse::<i64>() else {
            continue;
        };
        if !seen.insert((doc_id, hit.page)) {
            continue;
        }
        if let Some(doc) = doc_map.get(&doc_id) {
            let url = doc
                .file_name
                .as_ref()
                .map(|_| format!("/api/docs/{}/file", doc.id));
            sources.push(SourceItem {
                doc_id: doc.id,
                title: doc.title.clone(),
                page: hit.page,
                url,
            });
        }
    }
    

    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_system_prompt_inserts_hits() {
        let hits = vec![qdrant::SearchHit {
            chunk_id: 1,
            score: 0.85,
            document_id: "10".to_string(),
            page: Some(3),
            heading: Some("児童手当".to_string()),
            text: "申請は役場窓口で行います。".to_string(),
        }];

        let prompt = build_system_prompt(&hits);
        assert!(!prompt.contains(PLACEHOLDER));
        assert!(prompt.contains("[Document 1] (Heading: 児童手当, page.3)"));
        assert!(prompt.contains("申請は役場窓口で行います。"));
    }

    #[tokio::test]
    async fn process_stream_line_sends_chunk_and_detects_done() {
        let line = r#"{"message":{"role":"assistant","content":"こんにちは"},"done":false}"#;
        assert_eq!(
            parse_stream_line(line).unwrap(),
            (Some("こんにちは".to_string()), false)
        );

        let (tx, mut rx) = mpsc::channel(4);
        let done = process_stream_line(line, &tx).await.unwrap();
        assert!(!done);
        assert!(rx.recv().await.is_some());

        let done_end = process_stream_line(
            r#"{"message":{"role":"assistant","content":""},"done":true}"#,
            &tx,
        )
        .await
        .unwrap();
        assert!(done_end);
        assert!(rx.try_recv().is_err());
    }
}

