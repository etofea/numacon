// PDF -> Markdown / ページ別テキスト変換
//
// 流れ: フロントがPDFを送信 -> upload_pdf で受信・検証
//       -> DoclingClient::convert_pdf で docling-serve に変換依頼
//       -> 結果検証 -> 日本語の不要な空白を除去 -> JSONからページ別テキストを作成
//       -> ページごとに文字数を数えて、OCRが必要なページを判定
//       -> { markdown, pages: [{ page, text, needs_ocr }], needs_ocr, ocr_pages } を返す
//
// 前提: OCRは使わない(AWS側で実施)。必要な環境変数は DOCLING_URL(下記参照)。

use anyhow::{bail, Context, Result};
use axum::{extract::Multipart, http::StatusCode, Json};
use reqwest::multipart::{Form, Part};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, time::Duration};

/// OCRが必要かの判定に使うしきい値(1ページの、空白を除いた文字数)。
/// これ未満のページは「文字が取れていない(スキャンしたページ等)」とみなす。
/// 表紙など文字の少ないページもOCR対象になるので、実物のPDFで試して調整する。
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
    /// true: このページはOCRが必要と思われる
    pub needs_ocr: bool,
}

/// 変換結果(全体のMarkdownと、ページごとのテキスト)
#[derive(Debug, Clone, Serialize)]
pub struct PdfConversion {
    pub markdown: String,
    pub pages: Vec<PageText>,
    /// true: OCRが必要なページが1つ以上ある
    pub needs_ocr: bool,
    /// OCRが必要なページの番号(例: [2, 5])
    pub ocr_pages: Vec<u32>,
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
        // Markdownには画像の目印(placeholder)が残るため、文字数は pages から数える
        let pages = extract_pages(&json);

        // OCRが必要なページの番号を集める
        let ocr_pages: Vec<u32> = pages.iter().filter(|p| p.needs_ocr).map(|p| p.page).collect();
        // ページが1つも取れなかった場合も、OCRが必要とみなす
        let needs_ocr = pages.is_empty() || !ocr_pages.is_empty();

        Ok(PdfConversion {
            markdown,
            pages,
            needs_ocr,
            ocr_pages,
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
pub(crate) fn remove_cjk_spaces(s: &str) -> String {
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

/// このページにOCRが必要そうか判定する。
/// 空白・改行を除いた文字数が OCR_MIN_CHARS 未満なら true。
fn page_needs_ocr(text: &str) -> bool {
    let count = text.chars().filter(|c| !c.is_whitespace()).count();
    count < OCR_MIN_CHARS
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

/// 要素の prov[0].page_no から、ページ番号を取り出す
fn page_no(item: &serde_json::Value) -> Option<u32> {
    let n = item.get("prov")?.get(0)?.get("page_no")?.as_u64()?;
    Some(n as u32)
}

/// 表1つ分の文字を取り出す(マスの文字を空白でつなぐ)
fn table_text(table: &serde_json::Value) -> String {
    let cells = table
        .get("data")
        .and_then(|d| d.get("table_cells"))
        .and_then(|c| c.as_array());
    let Some(cells) = cells else {
        return String::new();
    };
    cells
        .iter()
        .filter_map(|cell| cell.get("text").and_then(|t| t.as_str()))
        .map(|t| remove_cjk_spaces(t.trim()))
        .filter(|t| !t.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// doclingのJSON(DoclingDocument)から、ページごとのテキストとOCR判定を作る。
fn extract_pages(doc: &serde_json::Value) -> Vec<PageText> {
    // BTreeMap: ページ番号の昇順で取り出せる
    let mut by_page: BTreeMap<u32, Vec<String>> = BTreeMap::new();

    // 1. 先に全ページ分の「空の箱」を作る(文字が1つもないページも残すため)
    //    "pages" は {"1": {...}, "2": {...}} のように、キーがページ番号
    if let Some(all_pages) = doc.get("pages").and_then(|p| p.as_object()) {
        for key in all_pages.keys() {
            if let Ok(page) = key.parse::<u32>() {
                by_page.entry(page).or_default();
            }
        }
    }

    // 2. 本文の文を、ページの箱に入れる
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
            // ページ番号が取れない要素は対象外
            if let Some(page) = page_no(item) {
                by_page.entry(page).or_default().push(remove_cjk_spaces(text));
            }
        }
    }

    // 3. 表の文字も、ページの箱に入れる(表は texts ではなく tables に入っている)
    //    注意: 表の文字は、そのページの本文の後ろにまとめて付く
    if let Some(tables) = doc.get("tables").and_then(|t| t.as_array()) {
        for table in tables {
            let text = table_text(table);
            if text.is_empty() {
                continue;
            }
            if let Some(page) = page_no(table) {
                by_page.entry(page).or_default().push(text);
            }
        }
    }

    // 4. ページごとに1つの文章にまとめて、OCRが必要か判定する
    by_page
        .into_iter()
        .map(|(page, lines)| {
            let text = lines.join("\n");
            let needs_ocr = page_needs_ocr(&text);
            PageText {
                page,
                text,
                needs_ocr,
            }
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
/// { markdown, pages: [{ page, text, needs_ocr }], needs_ocr, ocr_pages } を返す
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

    #[test]
    fn blank_and_table_pages_are_judged_separately() {
        // 1ページ目: 本文あり / 2ページ目: 表だけ / 3ページ目: 文字なし
        let doc = serde_json::json!({
            "pages": {"1": {}, "2": {}, "3": {}},
            "texts": [
                {"label": "text", "text": "あ".repeat(60), "prov": [{"page_no": 1}]}
            ],
            "tables": [
                {"prov": [{"page_no": 2}],
                 "data": {"table_cells": [{"text": "い".repeat(30)}, {"text": "う".repeat(30)}]}}
            ]
        });
        let pages = extract_pages(&doc);
        let result: Vec<(u32, bool)> = pages.iter().map(|p| (p.page, p.needs_ocr)).collect();
        assert_eq!(result, vec![(1, false), (2, false), (3, true)]);
    }

    #[test]
    fn ocr_needed_boundary() {
        // しきい値の1つ手前はOCR必要、ちょうどなら不要
        assert!(page_needs_ocr(&"あ".repeat(OCR_MIN_CHARS - 1)));
        assert!(!page_needs_ocr(&"あ".repeat(OCR_MIN_CHARS)));
    }

    #[test]
    fn ocr_check_ignores_whitespace() {
        // 空白・改行は文字数に含めない
        let text = format!("{}{}", "あ".repeat(10), " \n".repeat(100));
        assert!(page_needs_ocr(&text));
    }
}