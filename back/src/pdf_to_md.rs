// PDF -> Markdown / ページ別テキスト変換
//
// 流れ: フロントがPDFを送信 -> upload_pdf で受信・検証
//       -> DoclingClient::convert_pdf で docling-serve に変換依頼
//       -> 結果検証 -> 日本語の不要な空白を除去 -> JSONからページ別テキストを作成
//       -> 文字数からOCRが必要なPDFかを判定
//       -> { markdown, pages: [{ page, text }], needs_ocr } を返す
//
// 前提: OCRは使わない(AWS側で実施)。必要な環境変数は DOCLING_URL(下記参照)。

use anyhow::{bail, Context, Result};
use axum::{extract::Multipart, http::StatusCode, Json};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, time::Duration};

/// OCRが必要かの判定に使うしきい値(空白を除いた合計文字数)。
/// これ未満なら「文字が取れていない(スキャンPDF等)」とみなす。
const OCR_MIN_CHARS: usize = 50;

// ---------------------------------------------------------------
// docling-serve のレスポンス(内部用。外部には公開しない)
// ---------------------------------------------------------------

#[derive(Deserialize)]
struct ConvertResponse {
    document: Document,
    // 返事に含まれない場合でも解析エラーにしない
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    errors: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Document {
    md_content: Option<String>,
    // ページ番号の取得に使う(DoclingDocument形式)
    json_content: Option<serde_json::Value>,
}

// ---------------------------------------------------------------
// 外部(フロント・他モジュール)へ返すデータ
// ---------------------------------------------------------------

/// 1ページ分のテキスト
#[derive(Debug, Clone, Serialize)]
pub struct PageText {
    pub page: u32,
    pub text: String,
}

/// 変換結果(全体のMarkdownと、ページごとのテキスト)
#[derive(Debug, Clone, Serialize)]
pub struct PdfConversion {
    pub markdown: String,
    pub pages: Vec<PageText>,
    /// true: 文字がほとんど取れていないため、OCRが必要と思われる
    pub needs_ocr: bool,
}

// ---------------------------------------------------------------
// docling-serve クライアント
// ---------------------------------------------------------------

pub struct DoclingClient {
    base_url: String,
    http: reqwest::Client,
}

impl DoclingClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let http = reqwest::Client::builder()
            // 大きいPDFは変換に時間がかかるため長めに設定
            .timeout(Duration::from_secs(300))
            .build()?;
        Ok(Self {
            // 末尾の "/" を除き、URL連結時に "//" になるのを防ぐ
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

        // to_formats は md と json の両方を指定する(jsonはページ番号の取得用)
        let form = Form::new()
            .part("files", part)
            .text("from_formats", "pdf")
            .text("to_formats", "md")
            .text("to_formats", "json")
            .text("do_ocr", "false") // OCRはAWS側で行うため不要
            .text("image_export_mode", "placeholder"); // 画像は埋め込まず目印のみ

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

        // 変換結果の検証(エラー欄 / status / 本文が空でないか)
        if !parsed.errors.is_empty() {
            bail!("変換エラー: {:?}", parsed.errors);
        }
        if let Some(s) = &parsed.status {
            if s != "success" {
                bail!("変換が成功しませんでした: status={s}");
            }
        }

        // 本文が空でもエラーにはしない(画像のみのPDFは needs_ocr = true で返す)
        let markdown = parsed.document.md_content.context("md_contentが空でした")?;
        let markdown = remove_cjk_spaces(&markdown);

        let json = parsed
            .document
            .json_content
            .context("json_contentが空でした")?;
        let pages = extract_pages(&json);

        // Markdownには画像の目印(placeholder)が残るため、文字数は pages から数える
        let needs_ocr = is_ocr_needed(&pages);

        Ok(PdfConversion {
            markdown,
            pages,
            needs_ocr,
        })
    }

    /// ファイルパスから読み込んで変換する(手元のPDFでの動作確認用)
    pub async fn convert_pdf_file(&self, path: &Path) -> Result<PdfConversion> {
        let bytes = tokio::fs::read(path).await?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("input.pdf");
        self.convert_pdf(name, bytes).await
    }
}

// ---------------------------------------------------------------
// テキスト整形
// ---------------------------------------------------------------

/// 日本語の文字どうしの間に入る、不要な半角スペースを取り除く
/// (PDFの行の折り返し位置で入る空白への対策)
/// 半角英数との間のスペースは意味があるため残す
fn remove_cjk_spaces(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    for (i, &c) in chars.iter().enumerate() {
        // 前後の文字を参照するため、先頭・末尾の範囲チェックを先に行う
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

/// OCRが必要そうなPDFか判定する。
/// 空白・改行を除いた合計文字数が OCR_MIN_CHARS 未満なら true。
/// (スキャンしたPDFや、文字を図形にした広報誌などを想定)
fn is_ocr_needed(pages: &[PageText]) -> bool {
    let total: usize = pages
        .iter()
        .map(|p| p.text.chars().filter(|c| !c.is_whitespace()).count())
        .sum();
    total < OCR_MIN_CHARS
}

/// 日本語(CJK)の文字かどうか
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3000}'..='\u{303F}'   // 句読点・記号
        | '\u{3040}'..='\u{30FF}' // ひらがな・カタカナ
        | '\u{4E00}'..='\u{9FFF}' // 漢字
        | '\u{FF00}'..='\u{FFEF}' // 全角英数・記号
    )
}

/// doclingのJSON(DoclingDocument)から、ページごとのテキストを作る。
/// texts[] の各要素が持つ prov[0].page_no でページを判定する。
fn extract_pages(doc: &serde_json::Value) -> Vec<PageText> {
    // BTreeMap: ページ番号の昇順で取り出せる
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

            // ページ番号が取れない要素は対象外
            let page = item
                .get("prov")
                .and_then(|p| p.get(0))
                .and_then(|p| p.get("page_no"))
                .and_then(|n| n.as_u64());
            if let Some(page) = page {
                by_page.entry(page as u32).or_default().push(text);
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

// ---------------------------------------------------------------
// APIハンドラ
// ---------------------------------------------------------------

fn bad_request<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, e.to_string())
}

/// POST: multipartの "file" フィールドにPDFを入れて送ると、
/// { markdown, pages: [{ page, text }], needs_ocr } を返す
///
/// エラーの区別:
///   400 ... 送信内容の誤り(fileなし・PDFではない)
///   500 ... このサーバー側の設定の問題
///   502 ... docling-serve側の失敗(接続不可・変換エラー)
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

    // 拡張子ではなく中身で判定する(PDFは先頭が "%PDF")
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
        assert_eq!(
            remove_cjk_spaces("焼いていたとこ ろ、泡立つ土 ができた"),
            "焼いていたところ、泡立つ土ができた"
        );
        // 半角英数との間の空白は、そのまま残す
        assert_eq!(remove_cjk_spaces("3000 年頃 and Rust"), "3000 年頃 and Rust");
    }

    #[test]
    fn extract_pages_groups_by_page() {
        // ヘッダー/フッターと空文字は除外され、ページごとにまとまること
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

    // テスト用に、指定した文字を並べた1ページ分のデータを作る
    fn page_with(text: String) -> Vec<PageText> {
        vec![PageText { page: 1, text }]
    }

    #[test]
    fn ocr_needed_when_no_pages() {
        // 文字が1つも取れていない(画像のみのPDF)
        assert!(is_ocr_needed(&[]));
    }

    #[test]
    fn ocr_needed_boundary() {
        // しきい値の1つ手前はOCR必要、ちょうどなら不要
        assert!(is_ocr_needed(&page_with("あ".repeat(OCR_MIN_CHARS - 1))));
        assert!(!is_ocr_needed(&page_with("あ".repeat(OCR_MIN_CHARS))));
    }

    #[test]
    fn ocr_check_ignores_whitespace() {
        // 空白・改行は文字数に含めない
        let text = format!("{}{}", "あ".repeat(10), " \n".repeat(100));
        assert!(is_ocr_needed(&page_with(text)));
    }
}