// Textract(AWSのOCR)の結果JSON -> Markdown / ページ別テキスト変換
//
// 流れ: ページ番号つきのTextractのJSONを受け取る
//       -> ページ番号の小さい順に並べる
//       -> 各ページの Blocks 欄から、BlockType が LINE のものだけ Text を集める
//       -> 余分な空白を消し、1ページ分の文章にする
//       -> ページごとに <!-- page: N --> を付けて、1つのMarkdownにつなぐ
//
// 前提:
//   ・同期方式(DetectDocumentText)の結果を想定。JSON内の Page は常に1なので、
//     ページ番号は「画像を送った側」が覚えておき、JSONと一緒に渡す。
//   ・表(TABLE / CELL)は DetectDocumentText では出ないため、ここでは扱わない(#28)。

use anyhow::{bail, Result};

use crate::pdf_to_md::{remove_cjk_spaces, PageText};

/// 変換結果(全体のMarkdownと、ページごとのテキスト)
#[derive(Debug, Clone)]
pub struct TextractMarkdown {
    pub markdown: String,
    /// pdf_to_md.rs と同じ形。OCR済みなので needs_ocr は常に false
    pub pages: Vec<PageText>,
}

/// 1ページ分のJSONから、LINE(1行)の文字だけを取り出す。
/// Blocks欄が無ければ None(JSONの形が違う)。
fn lines_from_json(json: &serde_json::Value) -> Option<Vec<String>> {
    let blocks = json.get("Blocks")?.as_array()?;

    let mut lines = Vec::new();
    for block in blocks {
        // LINE 以外は使わない(WORD は LINE と重複、PAGE は枠)
        let block_type = block.get("BlockType").and_then(|t| t.as_str()).unwrap_or("");
        if block_type != "LINE" {
            continue;
        }
        let text = block.get("Text").and_then(|t| t.as_str()).unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        lines.push(remove_cjk_spaces(text));
    }
    Some(lines)
}

/// (ページ番号, TextractのJSON) の一覧を、Markdownとページ別テキストに変換する。
/// 渡す順番はばらばらでもよい(中で番号順に並べる)。
pub fn textract_pages_to_md(inputs: &[(u32, serde_json::Value)]) -> Result<TextractMarkdown> {
    // 1. ページ番号の小さい順に並べる(元のデータは触らず、参照だけ並べる)
    let mut sorted: Vec<&(u32, serde_json::Value)> = inputs.iter().collect();
    sorted.sort_by_key(|(page, _)| *page);

    let mut pages: Vec<PageText> = Vec::new();

    // ★ ページを1つずつ見る
    for (page, json) in sorted {
        // 同じ番号が2回来たら、渡し間違いなのでエラーにする
        if pages.last().map(|p| p.page) == Some(*page) {
            bail!("ページ番号 {page} が重複しています");
        }

        // 2〜4. Blocks欄から、LINEの文字を集める
        let Some(lines) = lines_from_json(json) else {
            bail!("ページ {page}: TextractのJSONに Blocks 欄がありません");
        };

        // 5〜6. 行を改行でつないで1ページ分の文章にし、記録する
        pages.push(PageText {
            page: *page,
            text: lines.join("\n"),
            needs_ocr: false,
        });
    }

    // 7. ページ順に、<!-- page: N --> を付けて1つのMarkdownにつなぐ
    let markdown = pages
        .iter()
        .map(|p| format!("<!-- page: {} -->\n{}", p.page, p.text))
        .collect::<Vec<_>>()
        .join("\n\n");

    Ok(TextractMarkdown { markdown, pages })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 本物のTextractの返事に近い形の見本(PAGE / LINE / WORD が入っている)
    fn sample_page(lines: &[&str]) -> serde_json::Value {
        let mut blocks = vec![json!({"BlockType": "PAGE", "Id": "p"})];
        for (i, line) in lines.iter().enumerate() {
            blocks.push(json!({"BlockType": "LINE", "Id": format!("l{i}"), "Text": line}));
            // WORD は LINE と同じ文字を持つ(使うと二重になる)
            blocks.push(json!({"BlockType": "WORD", "Id": format!("w{i}"), "Text": line}));
        }
        json!({"DocumentMetadata": {"Pages": 1}, "Blocks": blocks})
    }

    #[test]
    fn uses_only_line_blocks() {
        let input = vec![(1, sample_page(&["見出し", "本文です"]))];
        let result = textract_pages_to_md(&input).unwrap();
        // WORD が混ざらず、LINE の2行だけになる
        assert_eq!(result.pages[0].text, "見出し\n本文です");
    }

    #[test]
    fn removes_cjk_spaces_and_empty_lines() {
        let input = vec![(1, sample_page(&["焼いていたとこ ろ", "  ", "3000 年頃"]))];
        let result = textract_pages_to_md(&input).unwrap();
        // 日本語どうしの空白は消え、空の行は捨てられ、半角数字との空白は残る
        assert_eq!(result.pages[0].text, "焼いていたところ\n3000 年頃");
    }

    #[test]
    fn sorts_pages_and_adds_page_markers() {
        // 3ページ目 → 1ページ目の順に渡しても、番号順に並ぶ
        let input = vec![(3, sample_page(&["三"])), (1, sample_page(&["一"]))];
        let result = textract_pages_to_md(&input).unwrap();
        assert_eq!(
            result.markdown,
            "<!-- page: 1 -->\n一\n\n<!-- page: 3 -->\n三"
        );
        assert_eq!(result.pages.len(), 2);
        assert_eq!(result.pages[0].page, 1);
        assert!(!result.pages[0].needs_ocr);
    }

    #[test]
    fn page_without_lines_stays_as_empty_page() {
        // 文字が1つも読めなかったページも、ページとして残る
        let input = vec![(2, sample_page(&[]))];
        let result = textract_pages_to_md(&input).unwrap();
        assert_eq!(result.pages[0].text, "");
        assert_eq!(result.markdown, "<!-- page: 2 -->\n");
    }

    #[test]
    fn error_when_blocks_missing() {
        let input = vec![(1, json!({"DocumentMetadata": {"Pages": 1}}))];
        let err = textract_pages_to_md(&input).unwrap_err().to_string();
        assert!(err.contains("Blocks"));
    }

    #[test]
    fn error_when_page_number_duplicated() {
        let input = vec![(1, sample_page(&["あ"])), (1, sample_page(&["い"]))];
        let err = textract_pages_to_md(&input).unwrap_err().to_string();
        assert!(err.contains("重複"));
    }

    #[test]
    fn empty_input_gives_empty_result() {
        let result = textract_pages_to_md(&[]).unwrap();
        assert_eq!(result.markdown, "");
        assert!(result.pages.is_empty());
    }
}