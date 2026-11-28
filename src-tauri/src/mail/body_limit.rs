use crate::security::redact_error;

pub(crate) async fn read_response_body_limited(
    mut response: reqwest::Response,
    limit: usize,
    context: &str,
    too_large: &str,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large.into());
    }
    let capacity = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or_default()
        .min(limit);
    let mut body = Vec::with_capacity(capacity);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| redact_error(&error, context))?
    {
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(too_large.into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::read_response_body_limited;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn response(body: Vec<u8>, content_length: bool) -> reqwest::Response {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 2048];
            let _ = socket.read(&mut request).await;
            let length = if content_length {
                format!("Content-Length: {}\r\n", body.len())
            } else {
                String::new()
            };
            let headers = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n{length}\r\n");
            socket.write_all(headers.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
        });
        reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn unknown_length_response_stops_at_the_cumulative_limit() {
        // Failure modes: unknown Content-Length is fully buffered before the
        // size check, or the limit check permits one byte beyond the cap.
        let response = response(vec![b'x'; 6], false).await;
        let error = read_response_body_limited(response, 5, "test body", "too large")
            .await
            .unwrap_err();
        assert_eq!(error, "too large");
    }

    #[tokio::test]
    async fn response_at_the_limit_is_accepted() {
        // Failure mode: a valid response exactly at its service limit fails.
        let response = response(vec![b'x'; 5], false).await;
        assert_eq!(
            read_response_body_limited(response, 5, "test body", "too large")
                .await
                .unwrap(),
            vec![b'x'; 5]
        );
    }

    #[tokio::test]
    async fn oversized_declared_response_is_rejected_before_reading() {
        // Failure mode: a known oversized response is consumed despite its
        // declared length already exceeding the policy.
        let response = response(vec![b'x'; 6], true).await;
        let error = read_response_body_limited(response, 5, "test body", "too large")
            .await
            .unwrap_err();
        assert_eq!(error, "too large");
    }
}
