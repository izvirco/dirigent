use anyhow::{Result, bail};
use axum::extract::ws::{Message, WebSocket};
use dirigent_protocol::upload::{Reply, Request};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tracing::warn;

const SILENCE: Duration = Duration::from_secs(60);
const CLOSE_WAIT: Duration = Duration::from_secs(5);
const PART: &str = "part";
const LONGEST_NAME: usize = 255;

pub fn remove_parts_of_a_crash(attachments: &Path) {
    for entry in std::fs::read_dir(attachments).into_iter().flatten().flatten() {
        if entry.path().extension().is_some_and(|extension| extension == PART) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

pub async fn receive(mut socket: WebSocket, attachments: PathBuf) {
    let dir = attachments.join(uuid::Uuid::new_v4().simple().to_string());
    let part = dir.with_extension(PART);
    let reply = match save(&mut socket, &part, &dir).await {
        Ok(path) => Reply::Saved(path.to_string_lossy().into_owned()),
        Err(e) => {
            warn!("upload: {e:#}");
            let _ = tokio::fs::remove_dir_all(&part).await;
            Reply::Failed(format!("{e:#}"))
        }
    };
    let told = answer(&mut socket, reply).await;
    // Closed with frames unread, TCP resets the connection, which can take the reply with it.
    let until_closed = async { while let Some(Ok(_)) = socket.recv().await {} };
    if told.is_ok() {
        let _ = tokio::time::timeout(CLOSE_WAIT, until_closed).await;
    }
}

async fn save(socket: &mut WebSocket, part: &Path, dir: &Path) -> Result<PathBuf> {
    let Message::Text(start) = next(socket).await? else { bail!("an upload starts with its name") };
    let Request::Start { name } = serde_json::from_str(&start)? else { bail!("an upload starts with its name") };
    let name = file_name(&name);
    tokio::fs::create_dir_all(part).await?;
    let mut file = tokio::fs::File::create(part.join(&name)).await?;
    let mut received = 0;
    loop {
        match next(socket).await? {
            Message::Binary(bytes) => {
                file.write_all(&bytes).await?;
                received += bytes.len() as u64;
                answer(socket, Reply::Received(received)).await?;
            }
            Message::Text(text) if serde_json::from_str::<Request>(&text)? == Request::End => break,
            Message::Close(_) => bail!("cut off after {received} bytes"),
            _ => {}
        }
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(part, dir).await?;
    Ok(dir.join(name))
}

async fn next(socket: &mut WebSocket) -> Result<Message> {
    match tokio::time::timeout(SILENCE, socket.recv()).await {
        Ok(Some(Ok(message))) => Ok(message),
        Ok(_) => bail!("cut off"),
        Err(_) => bail!("nothing came for {} s", SILENCE.as_secs()),
    }
}

async fn answer(socket: &mut WebSocket, reply: Reply) -> Result<()> {
    Ok(socket.send(Message::Text(serde_json::to_string(&reply)?.into())).await?)
}

fn file_name(name: &str) -> String {
    let mut name = name.replace(char::is_whitespace, " ").replace(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c), "_");
    if name.trim_matches(['.', ' ']).is_empty() {
        return "file".into();
    }
    if name.len() > LONGEST_NAME {
        let extension = name.rfind('.').map(|dot| name[dot..].to_owned()).filter(|e| e.len() < 32).unwrap_or_default();
        name.truncate(name.floor_char_boundary(LONGEST_NAME - extension.len()));
        name.push_str(&extension);
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_the_disk_takes() {
        assert_eq!(file_name("my:\u{3000}../notes.txt"), "my_ .._notes.txt");
        assert_eq!(["..", "", " . "].map(file_name), ["file"; 3]);
        let long = file_name(&format!("{}.pdf", "書".repeat(100)));
        assert_eq!((long.len(), long.ends_with("書.pdf")), (253, true));
        assert_eq!(file_name(&"a".repeat(300)).len(), LONGEST_NAME);
    }
}
