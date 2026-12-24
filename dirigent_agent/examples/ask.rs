use anyhow::{Context, Result};
use dirigent_agent::config::{self, Dirs};
use dirigent_agent::proxy::{Chunk, Message, Model, Part, Proxy, Request};
use dirigent_protocol::transcript::Api;
use std::io::Write;
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let (mut model, mut effort, mut system, mut codex, mut list, mut prompt) =
        ("claude-haiku-5-5".to_owned(), None, String::new(), false, false, vec![]);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--model" => model = value()?,
            "--effort" => effort = Some(value()?),
            "--system" => system = value()?,
            "--codex" => codex = true,
            "--models" => list = true,
            _ => prompt.push(arg),
        }
    }

    let tmp = tempfile::tempdir()?;
    let dirs = Dirs { config: tmp.path().join("config"), data: tmp.path().join("data") };
    let proxy = match (std::env::var("DIRIGENT_PROXY_URL"), std::env::var("DIRIGENT_PROXY_KEY")) {
        (Ok(url), Ok(api_key)) => config::Proxy { url, api_key, management_key: String::new() },
        _ => {
            let real = Dirs { config: dirs.config.clone(), data: format!("{}/.local/share/dirigent", std::env::var("HOME")?).into() };
            config::Proxy { management_key: String::new(), ..config::Proxy::load(&real)? }
        }
    };
    anyhow::ensure!(!proxy.api_key.is_empty(), "no proxy: set DIRIGENT_PROXY_URL and DIRIGENT_PROXY_KEY");
    config::Proxy::update(&dirs, |own| {
        *own = proxy;
        Ok(())
    })?;
    let proxy = Proxy::new(dirs);

    if list {
        for Model { id, name, owner, api, context_window, max_output, efforts, price, .. } in proxy.models().await? {
            let price = format!("${} in, ${} out", price.input, price.output);
            println!("{id}  {name}  ({owner}, {api:?})  {context_window} tokens, {max_output} out  [{}]  {price}", efforts.join(" "));
        }
        return Ok(());
    }

    let mut model = proxy.model(&model).await?;
    if codex {
        model.api = Api::Codex;
    }
    let messages = [Message::User(vec![Part::Text(prompt.join(" "))])];
    let request = Request {
        model: &model,
        system: &system,
        messages: &messages,
        tools: &[],
        effort: effort.as_deref(),
        max_output: None,
        cache_key: "",
        compact_at: None,
        message_thread: None,
    };
    let mut block = None;
    let mut on = |chunk: Chunk| {
        let (index, text) = match chunk {
            Chunk::Start | Chunk::Compacting | Chunk::Compacted => return,
            Chunk::Thinking { index, delta } => (index, format!("\x1b[2m{delta}\x1b[0m")),
            Chunk::Text { index, delta } => (index, delta),
            Chunk::ToolCall { index, name, input, .. } => (index, format!("[{name} {input}]")),
        };
        if block.replace(index).is_some_and(|before| before != index) {
            println!();
        }
        print!("{text}");
        let _ = std::io::stdout().flush();
    };
    let reply = proxy.stream(&request, &mut on, &CancellationToken::new()).await;
    println!();
    let (message, usage) = (&reply.message, &reply.message.usage);
    eprintln!(
        "\x1b[2m{:?}: {} in, {} out, {} read from and {} written to the cache, ${:.6}\x1b[0m",
        message.stop,
        usage.input,
        usage.output,
        usage.cache_read,
        usage.cache_write,
        usage.cost.total()
    );
    if let Some(error) = &message.error {
        anyhow::bail!("{error} ({:?})", reply.failure);
    }
    Ok(())
}
