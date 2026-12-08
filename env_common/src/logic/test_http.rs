//! A local HTTP server for tests: fixed responses, and the requests it got.

pub(crate) struct Server {
    pub address: String,
    pub requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

pub(crate) type Route = (u16, Vec<(String, String)>, Vec<u8>);

pub(crate) async fn serve(
    routes: impl Fn(&str) -> Option<Route> + Send + Sync + 'static,
) -> Server {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = requests.clone();
    let routes = std::sync::Arc::new(routes);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let routes = routes.clone();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 8192];
                let n = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..n]).to_string();
                let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                let auth = request
                    .lines()
                    .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("")
                    .to_string();
                seen.lock()
                    .unwrap()
                    .push(format!("{path} {auth}").trim().to_string());
                let (status, headers, body) =
                    routes(&path).unwrap_or((404, vec![], b"not found".to_vec()));
                let mut response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\n");
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.write_all(&body).await;
            });
        }
    });
    Server { address, requests }
}
