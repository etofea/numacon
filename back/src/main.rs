mod pdf_to_md;
mod sqlite;
mod chunker;
mod embedding;
mod qdrant;
mod rag;
mod notices;

use axum::{
    Json, Router, extract::{
        Multipart, Path, State, multipart, DefaultBodyLimit
    }, http::StatusCode, middleware::IntoMapRequestResult, response::{
        IntoResponse, sse::{
            Event,
            KeepAlive,
            Sse
        },
    }, routing::{delete, get, post, put},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    convert::Infallible, fmt::format, net::SocketAddr, option, path, str, string, sync::Arc, task::Context, time::Duration,
};
use tokio::sync::{self, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tower_http::cors::CorsLayer;
use sqlx::{SqlitePool, pool};
use sqlite::DocRecord;
use qdrant_client::Qdrant;
use serde_json::json;

const MAC_QUESTION_CHARS: usize = 500; // 入力テキスト制限
const SEARCH_LIMIT: u64 = 5; // 検索件数制限値
const MAX_DOC_TITLE_CHARS: usize = 100;
const MAX_CIRCULAR_TITLE_CHARS: usize = 100;
const MAX_CIRCULAR_CONTENT_CHARS: usize = 2000;
const MAX_DOC_CONTENT_CHARS: usize = 2000;


//INFO 構造体定義

// [deserialize] json -> struct構造体
#[derive(Deserialize)]
// POST /api/chatに送信されるjson形式をrust構造体に変換
struct chatReq {
    message: String,
}

#[derive(Serialize)]
// 資料一覧登録APIの応答
struct docListRes {
    docs: Vec<DocRecord>,
}

#[derive(Serialize)]
// 資料登録時の応答 <- POSt /api/admin/docs
struct DocCreateRes {
    id: i64,
    status: String,
}


#[derive(Clone)]
//アプリケーションの状態
pub struct appState {
    pub db: SqlitePool,
    qdrant: Arc<Qdrant>,
    chat_model: String,
    score_thd: f32,
}

//INFO ここからmain処理

async fn send_sse_err(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    msg: String
) {
    let data = serde_json::to_string(&json!({ "message": msg})).unwrap();
    // dataの結果に対して、unwrap -> panicならerror, 成功ならdone
    let _ = tx.send(Ok(Event::default().event("error").data(data))).await;
    let _ = tx.send(Ok(Event::default().event("done").data("{}"))).await;

}

async fn send_sse_not_found(
    tx: &mpsc::Sender<Result<Event, Infallible>>
) {
    let data = serde_json::to_string(&json!({
            "message": "reference materials was not found"
    }))
    .unwrap();
    // fail
    let _ = tx
        .send(Ok(Event::default().event("not_found").data(data)))
        .await;
    // success
    let _ = tx
        .send(Ok(Event::default().event("done").data("{}"))).await;

}

//INFO 1. POST /api/chat: sse straming
async fn chat_handler(
    State(state): State<appState>,
    Json(payload): Json<chatReq>
) -> Result<Sse<ReceiverStream<Result<Event, Infallible>>>, (StatusCode, Json<serde_json::Value>)> {
    let trimmed = payload.message.trim();
    if trimmed.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "empty_message",
                    "message": "input text"
                }
            })),
        ));
    }
    if payload.message.chars().count() > MAC_QUESTION_CHARS {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "code": "message_to_long",
                    "message": format!("質問長すぎンゴね")
                }
            })),
        ));
    }

    let (tx, rx) = mpsc::channel(32); // ???

    tokio::spawn(async move {
        let user_msg = payload.message;
        println!("recv chat: {}", user_msg);

        //INFO 質問のベクトル化の実行、Qdrantをコサイン類似度を適用して検索、閾値の適用
        let hits = match rag::search_relevant_chunks(&state.qdrant, &user_msg, state.score_thd, SEARCH_LIMIT).await {
            Ok(h) => h,
            Err(e) => {
                send_sse_err(&tx, format!("failed to search ref: {e}")).await;
                return ;
            }
        };

        // 閾値以上の資料が無い場合、LLMを呼ばずにnot_foundを送信して終了(done)
        if hits.is_empty() {
            send_sse_not_found(&tx).await;
            return ;
        }

        let system_prompt = rag::build_system_prompt(&hits); // システムプロンプトに資料を埋め込む(hits)

        // Ollama(/api/chat)からストリーミングで果糖を受信し、chunkイベントをフロントに逐次送信
        if let Err(e) =
        rag::stream_chat_answer(&system_prompt, &user_msg, &state.chat_model, &tx).await
        {
            send_sse_err(&tx, format!("failed generate answer text: {e}")).await;
            return ;
        }

        let sources = rag::build_sources(&state.db, &hits).await;
        let sources_json = serde_json::to_string(&rag::SourcesData { sources }).unwrap();
        let sources_event = Event::default().event("sources").data(sources_json);
        let _ = tx.send(Ok(sources_event)).await;

        // 完了イベント
        let done_event = Event::default().event("done").data("{}");
        let _ = tx.send(Ok(done_event)).await;
    });

    Ok(Sse::new(ReceiverStream::new(rx)))
}

//INFO 2. POST /api/admin/docs: 資料新規登録
async fn create_doc_handler(
        State(state): State<appState>,
        mut multipart: Multipart,
    ) -> Result<Json<DocCreateRes>, (StatusCode, Json<serde_json::Value>)> {
    // 各データの定義(上書き可変数)
    let mut title = String::new();
    let mut category = String::new();
    let mut schedule = String::new();
    let mut content: Option<String> = None;
    let mut publish = String::new();
    let mut file_name: Option<String> = None;

    // 入力された情報の登録
    while let Ok(Some(mut filed)) = multipart.next_field().await {
        let name = filed.name().unwrap_or("").to_string();
        println!("string: {}", name);
        match name.as_str() {
            "schedule" => schedule = filed.text().await.unwrap_or_default(),
            "publish" => publish = filed.text().await.unwrap_or_default(),
            "title" => title = filed.text().await.unwrap_or_default(),
            "category" => category = filed.text().await.unwrap_or_default(),
            "content" => content = Some(filed.text().await.unwrap_or_default()),
            "file" => {
                if let Some(fname) = filed.file_name() {
                    file_name = Some(fname.to_string());
                }
                //TODO サイズ制限?
                while let Ok(Some(_chunk)) = filed.chunk().await {} //INFO ファイルを最後まで読み切る(速度低下？)
            }
            _ => {}
        }
    }
    println!("schedule: {}", schedule);

    if title.trim().is_empty() || category.trim().is_empty() {
            println!("BAD REQUEST: title or category are empty.");
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "code": "missing_title_or_category",
                        "message": "empty title or category or either of them"
                    }
                })),
            ));
        }

        let (max_title, max_content) = match category.as_str() {
            "circular" | "回覧板" => (MAX_CIRCULAR_TITLE_CHARS, MAX_CIRCULAR_CONTENT_CHARS),
            _ => (MAX_DOC_TITLE_CHARS, MAX_DOC_CONTENT_CHARS)
        };

        if title.chars().count() > max_title {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {
                                "code": "title_too_long",
                                "message": "title is too long"
                            }
                        })),
                    ));
                }

        if let Some(ref text) = content {
            if text.chars().count() > max_content {
                return Err((
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                       "error": {
                           "code": "content_too_long",
                           "message": "content is too long"
                       } 
                    })),
                ));
            }
        }

    let new_id = sqlite::insert_doc(
        &state.db,
        &title,
        &category,
        content.as_deref(),
        file_name.as_deref(),
        &schedule,
        &publish
    )
    .await
    // error出力
    .map_err(|e| {
        println!("database insert error: {}", e);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "error": {
                    "code": "failed_regist_ref",
                    "message": "failed to regist reference"
                }
            })),
        )
    })?;

    println!("registration complete!: iD {}", new_id);

    Ok(Json(DocCreateRes { id: new_id, status: "pending".to_string(), }))
}

//INFO 3. GET /api/admin/docs: 資料一覧の取得
async fn list_doc_handler(
    State(state): State<appState>
) -> Result<Json<docListRes>, StatusCode>{
    let docs = sqlite::get_all_docs(&state.db)
        .await
    .map_err(|e| { // error出力
        println!("database fetch error :{}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    Ok(Json(docListRes { docs }))
}

//INFO 4. DELETE /api/admin/docs/{id}: 資料の削除
async fn delete_doc_handler(
    State(state): State<appState>,
    Path(id): Path<i64>
) -> impl IntoResponse {
    match sqlite::delete_doc(&state.db, id).await {
        Ok(true) => {
            println!("delete docs successfully: id {}", id);
            StatusCode::NO_CONTENT
        }
        Ok(false) => {
            println!("fucking docs not found: id {}", id);
            StatusCode::NOT_FOUND
        }
        Err(e) => {
            println!("fuckig database delete error: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        }
    }
}

#[tokio::main]

async fn main() {

    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| "./data".to_string());
    let db_url = format!("sqlite:{}/numacon.db", data_dir); // db場所の定義

    let pool = sqlite::init_db(&db_url)
        .await
        .expect("failed to initialize sqlite database");

    let qdrant = Arc::new(qdrant::client().expect("failed to initialize qdrant client"));
    let chat_model = std::env::var("OLLAMA_CHAT_MODEL")
        .unwrap_or_else(|_| "llm-jp-4-v1".to_string()); // 無い場合はこのモデルを指定
    let score_thd = std::env::var("SEARCH_SCORE_THD")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(0.4); //していない場合はこの値を採用

    let state = appState {
        db: pool,
        qdrant,
        chat_model,
        score_thd,
    };


    let admin_routes = Router::new()
        .route("/docs", post(create_doc_handler).get(list_doc_handler))
        .route("/docs/{id}", delete(delete_doc_handler))
        .route("/notices", post(notices::create_notice_handler))
        .route(
            "/notices/{id}",
            put(notices::update_notice_handler).delete(notices::delete_notice_handler),
        )
        .route("/pdf-to-md", post(pdf_to_md::upload_pdf))
        .layer(DefaultBodyLimit::max(20 * 1024 * 1024));

    let app = Router::new()
        .route("/api/chat", post(chat_handler)) // FIXME
        .route("/api/notices", get(notices::list_notices_handler))
        .nest("/api/admin", admin_routes)
        .with_state(state)
        .layer(CorsLayer::permissive());


    // start up Docker
    let addr = SocketAddr::from(([0, 0, 0, 0], 8080));
    println!("backed server running on http://{}", addr);

    let Listener = tokio::net::TcpListener::bind(addr).await.unwrap(); // ポート開放を行い、外部からTCP接続を受け入れる。失敗時はpanic(unwrap())で終了
    axum::serve(Listener, app).await.unwrap(); // listnerが接続を受け付けるたびにapp内の適切な関数へ処理を振り分ける
}

