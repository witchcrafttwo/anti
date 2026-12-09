use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{http::StatusCode, Json};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::sync::oneshot;

const MAX_RECEIPTS: usize = 256;

pub type ControlResponse = (StatusCode, Json<Value>);

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum OperationStatus {
    Processing,
    Completed,
    Failed,
    Unknown,
}

#[derive(Clone, Serialize)]
struct OperationReceipt {
    id: String,
    status: OperationStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

#[derive(Clone, Default)]
pub struct ControlOperations {
    receipts: Arc<Mutex<VecDeque<OperationReceipt>>>,
}

pub fn valid_operation_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn control_error(status: StatusCode, message: impl AsRef<str>) -> ControlResponse {
    (
        status,
        Json(json!({ "ok": false, "error": message.as_ref() })),
    )
}

fn receipt_response(status: StatusCode, receipt: &OperationReceipt) -> ControlResponse {
    (status, Json(json!({ "ok": true, "operation": receipt })))
}

impl ControlOperations {
    pub fn get(&self, id: &str) -> ControlResponse {
        let receipts = self.receipts.lock().expect("control operation store poisoned");
        match receipts.iter().find(|receipt| receipt.id == id) {
            Some(receipt) => receipt_response(StatusCode::OK, receipt),
            None => control_error(StatusCode::NOT_FOUND, "この受付 ID の操作記録がありません"),
        }
    }

    /// The tracked route returns a receipt immediately. The legacy mode route
    /// keeps its synchronous response for existing API clients.
    pub async fn run<T: Serialize + Send + 'static>(
        &self,
        operation_id: Option<String>,
        enqueue: impl FnOnce(oneshot::Sender<Result<T, String>>) -> bool,
        (timeout, timeout_message): (Duration, &'static str),
        unavailable_message: &'static str,
        describe: impl FnOnce(T) -> Option<String> + Send + 'static,
    ) -> ControlResponse {
        if let Some(id) = operation_id {
            return self.submit(id, enqueue, unavailable_message, describe);
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        if !enqueue(reply_tx) {
            return control_error(StatusCode::SERVICE_UNAVAILABLE, unavailable_message);
        }
        match tokio::time::timeout(timeout, reply_rx).await {
            Ok(Ok(Ok(live))) => (StatusCode::OK, Json(json!({ "ok": true, "live": live }))),
            Ok(Ok(Err(message))) => control_error(StatusCode::BAD_REQUEST, message),
            _ => control_error(StatusCode::GATEWAY_TIMEOUT, timeout_message),
        }
    }

    fn submit<T: Send + 'static>(
        &self,
        id: String,
        enqueue: impl FnOnce(oneshot::Sender<Result<T, String>>) -> bool,
        unavailable_message: &'static str,
        describe: impl FnOnce(T) -> Option<String> + Send + 'static,
    ) -> ControlResponse {
        if !valid_operation_id(&id) {
            return control_error(StatusCode::BAD_REQUEST, "無効な受付 ID です");
        }
        let mut receipt = OperationReceipt {
            id,
            status: OperationStatus::Processing,
            message: None,
        };
        {
            let mut receipts = self.receipts.lock().expect("control operation store poisoned");
            if let Some(existing) = receipts.iter().find(|item| item.id == receipt.id) {
                return receipt_response(StatusCode::ACCEPTED, existing);
            }
            if receipts.len() >= MAX_RECEIPTS {
                let Some(index) = receipts
                    .iter()
                    .position(|item| item.status != OperationStatus::Processing)
                else {
                    return control_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        "処理中の操作が多いため受け付けられません",
                    );
                };
                receipts.remove(index);
            }
            receipts.push_back(receipt.clone());
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        if !enqueue(reply_tx) {
            receipt.status = OperationStatus::Failed;
            receipt.message = Some(unavailable_message.to_string());
            self.finish(&receipt);
            return receipt_response(StatusCode::ACCEPTED, &receipt);
        }

        let operations = self.clone();
        let mut result = receipt.clone();
        tokio::spawn(async move {
            (result.status, result.message) = match reply_rx.await {
                Ok(Ok(live)) => (OperationStatus::Completed, describe(live)),
                Ok(Err(message)) => (OperationStatus::Failed, Some(message)),
                Err(_) => (
                    OperationStatus::Unknown,
                    Some(
                        "Bot から実行結果を取得できませんでした。注文・建玉・LP の状態を確認してください。"
                            .to_string(),
                    ),
                ),
            };
            operations.finish(&result);
        });
        receipt_response(StatusCode::ACCEPTED, &receipt)
    }

    fn finish(&self, result: &OperationReceipt) {
        let mut receipts = self.receipts.lock().expect("control operation store poisoned");
        if let Some(receipt) = receipts.iter_mut().find(|item| item.id == result.id) {
            *receipt = result.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    #[tokio::test]
    async fn tracked_operation_outlives_the_post_and_reusing_its_id_does_not_enqueue() {
        let operations = ControlOperations::default();
        let mut reply = None;
        let (status, accepted) = operations
            .run(
                Some(ID.to_string()),
                |sender| {
                    reply = Some(sender);
                    true
                },
                (Duration::ZERO, "timeout"),
                "unavailable",
                Some,
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(accepted["operation"]["status"], "processing");

        let (_, duplicate) = operations
            .run::<String>(
                Some(ID.to_string()),
                |_| panic!("the same operation must be enqueued only once"),
                (Duration::ZERO, "timeout"),
                "unavailable",
                Some,
            )
            .await;
        assert_eq!(duplicate["operation"]["status"], "processing");

        reply
            .unwrap()
            .send(Ok("取消未確認 1 件".to_string()))
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let (_, receipt) = operations.get(ID);
                if receipt["operation"]["status"] != "processing" {
                    break receipt;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result["operation"]["status"], "completed");
        assert_eq!(result["operation"]["message"], "取消未確認 1 件");
    }
}
