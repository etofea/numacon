use axum::{extract::Multipart, http::StatusCode, Json};
use anyhow::{bail, Context, Result};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, time::Duration};

#[derive(Deserialize)]
struct ConvertResponse {
    document: Document,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Document {
    md_content: Option<String>,
    json_content: Option<serde_json::Value>,
}

/// 1ページ分のテキスト
#[derive(Debug, Clone, Serialize)]
pub struct PageText {
    pub page: u32,
    pub text: String,
}

/// 変換結果（全体のMarkdownと、ページごとのテキスト）
#[derive(Debug, Clone, Serialize)]
pub struct PdfConversion {
    pub markdown: String,
    pub pages: Vec<PageText>,
}

pub struct DoclingClient {
    base_url: String,
    http: reqwest::Client,
}

impl DoclingClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        })
    }

    /// 環境変数 DOCLING_URL を使う(未設定なら localhost:5001)
    pub fn from_env() -> Result<Self> {
        let url = std::env::var("DOCLING_URL")
            .unwrap_or_else(|_| "http://localhost:5001".to_string());
        Self::new(url)
    }

    /// PDFのバイト列を送り、Markdownとページごとのテキストを受け取る(OCRなし)
    pub async fn convert_pdf(&self, filename: &str, bytes: Vec<u8>) -> Result<PdfConversion> {
        let part = Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str("application/pdf")?;

        let form = Form::new()
            .part("files", part)
            .text("from_formats", "pdf")
            .text("to_formats", "md")
            .text("to_formats", "json") // ページ番号の取得に使う
            .text("do_ocr", "false") // OCRはAWS側で行うため不要
            .text("image_export_mode", "placeholder");

        let resp = self
            .http
            .post(format!("{}/v1/convert/file", self.base_url))
            .multipart(form)
            .send()
            .await
            .context("docling-serveに接続できません")?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("docling-serveがエラーを返しました: {status} {body}");
        }

        let parsed: ConvertResponse = resp.json().await.context("レスポンスの解析に失敗")?;
        if !parsed.errors.is_empty() {
            bail!("変換エラー: {:?}", parsed.errors);
        }
        if let Some(s) = &parsed.status {
            if s != "success" {
                bail!("変換が成功しませんでした: status={s}");
            }
        }

        let markdown = parsed.document.md_content.context("md_contentが空でした")?;
        if markdown.trim().is_empty() {
            bail!("テキストを取得できませんでした(画像のみのPDFの可能性があります。OCRは無効です)");
        }

        let markdown = remove_cjk_spaces(&markdown);

        let json = parsed
            .document
            .json_content
            .context("json_contentが空でした")?;
        let pages = extract_pages(&json);

        Ok(PdfConversion { markdown, pages })
    }

    /// ファイルパスから読み込んで変換する
    pub async fn convert_pdf_file(&self, path: &Path) -> Result<PdfConversion> {
        let bytes = tokio::fs::read(path).await?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("input.pdf");
        self.convert_pdf(name, bytes).await
    }
}

/// doclingのJSON(DoclingDocument)から、ページごとのテキストを作る。
/// texts[] の各要素が持つ prov[0].page_no でページを判定する。

/// 日本語の文字どうしの間に入る、不要な半角スペースを取り除く
/// (PDFの行の折り返し位置で入る空白への対策)
fn remove_cjk_spaces(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        if c == ' '
            && i > 0
            && i + 1 < chars.len()
            && is_cjk(chars[i - 1])
            && is_cjk(chars[i + 1])
        {
            continue;
        }
        out.push(c);
    }
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{303F}'   // 句読点・記号
        | '\u{3040}'..='\u{30FF}' // ひらがな・カタカナ
        | '\u{4E00}'..='\u{9FFF}' // 漢字
        | '\u{FF00}'..='\u{FFEF}' // 全角英数・記号
    )
}

fn extract_pages(doc: &serde_json::Value) -> Vec<PageText> {
    let mut by_page: BTreeMap<u32, Vec<String>> = BTreeMap::new();

    if let Some(texts) = doc.get("texts").and_then(|t| t.as_array()) {
        for item in texts {
            // ヘッダー・フッターは検索の邪魔になるので除外
            let label = item.get("label").and_then(|l| l.as_str()).unwrap_or("");
            if label == "page_header" || label == "page_footer" {
                continue;
            }
            let text = item.get("text").and_then(|t| t.as_str()).unwrap_or("").trim();
            if text.is_empty() {
                continue;
            }
            let text = remove_cjk_spaces(text);

            let page = item
                .get("prov")
                .and_then(|p| p.get(0))
                .and_then(|p| p.get("page_no"))
                .and_then(|n| n.as_u64());
            if let Some(page) = page {
                by_page.entry(page as u32).or_default().push(text.to_string());
            }
        }
    }

    by_page
        .into_iter()
        .map(|(page, lines)| PageText {
            page,
            text: lines.join("\n"),
        })
        .collect()
        
}

fn bad_request<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, e.to_string())
}

/// POST: multipartの "file" フィールドにPDFを入れて送ると、
/// { markdown, pages: [{ page, text }] } を返す
pub async fn upload_pdf(
    mut multipart: Multipart,
) -> Result<Json<PdfConversion>, (StatusCode, String)> {
    let mut pdf: Option<(String, Vec<u8>)> = None;

    while let Some(field) = multipart.next_field().await.map_err(bad_request)? {
        if field.name() == Some("file") {
            // bytes() でfieldを消費するので、先にファイル名を取り出す
            let filename = field.file_name().unwrap_or("upload.pdf").to_string();
            let bytes = field.bytes().await.map_err(bad_request)?;
            pdf = Some((filename, bytes.to_vec()));
            break;
        }
    }

    let (filename, bytes) = pdf.ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "multipartの file フィールドにPDFを指定してください".to_string(),
        )
    })?;

    // PDFファイルは先頭が "%PDF" で始まる
    if !bytes.starts_with(b"%PDF") {
        return Err((StatusCode::BAD_REQUEST, "PDFファイルではありません".to_string()));
    }

    let client = DoclingClient::from_env()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;

    let result = client
        .convert_pdf(&filename, bytes)
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, format!("{e:#}")))?;

    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
fn remove_cjk_spaces_works() {
    assert_eq!(remove_cjk_spaces("焼いていたとこ ろ、泡立つ土 ができた"), "焼いていたところ、泡立つ土ができた");
    // 半角英数との間の空白は、そのまま残す
    assert_eq!(remove_cjk_spaces("3000 年頃 and Rust"), "3000 年頃 and Rust");
}

    #[test]
    fn extract_pages_groups_by_page() {
        let doc = serde_json::json!({
            "texts": [
                {"label": "section_header", "text": "見出し", "prov": [{"page_no": 1}]},
                {"label": "text", "text": "1ページ目の本文", "prov": [{"page_no": 1}]},
                {"label": "page_footer", "text": "1", "prov": [{"page_no": 1}]},
                {"label": "text", "text": "2ページ目の本文", "prov": [{"page_no": 2}]},
                {"label": "text", "text": "", "prov": [{"page_no": 2}]}
            ]
        });
        let pages = extract_pages(&doc);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].page, 1);
        assert_eq!(pages[0].text, "見出し\n1ページ目の本文");
        assert_eq!(pages[1].page, 2);
        assert_eq!(pages[1].text, "2ページ目の本文");
    }
}