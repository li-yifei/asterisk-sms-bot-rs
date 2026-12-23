use notify::{event::CreateKind, RecursiveMode, Watcher};
use once_cell::sync::OnceCell;
use serde::Deserialize;
use std::path::Path;
use teloxide::dispatching::Dispatcher;
use teloxide::dispatching::UpdateFilterExt;
use teloxide::prelude::*;
use teloxide::types::Message;
use teloxide::types::ParseMode;
use teloxide::utils::command::BotCommands;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncSeek, AsyncSeekExt};
use tokio::sync::mpsc::channel;

#[derive(Deserialize)]
struct Config {
    sms: SmsConfig,
    bot: BotConfig,
}

#[derive(Deserialize)]
struct SmsConfig {
    path: String,
    history_path: String,
}

#[derive(Deserialize)]
struct BotConfig {
    token: String,
    admin_id: i64,
}

#[derive(BotCommands, Clone)]
#[command(
    rename_rule = "lowercase",
    description = "These commands are supported:"
)]
enum Command {
    #[command(description = "Show the last N lines of the history file.")]
    Tail(String),
    #[command(description = "Display this text.")]
    Help,
}

static CURRENT_CONFIG: OnceCell<Config> = OnceCell::new();

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut config_content = String::new();
    File::open("config.toml")
        .await?
        .read_to_string(&mut config_content)
        .await?;
    let config: Config = toml::from_str(&config_content)?;

    let config = CURRENT_CONFIG.get_or_init(|| config);

    let bot = Bot::new(config.bot.token.as_str());

    // Set up command handling
    let cmd_handler = Update::filter_message()
        .filter(|msg: Message| {
            msg.from
                .map(|user| user.id.0 as i64 == config.bot.admin_id)
                .unwrap_or(false)
        })
        .filter_command::<Command>()
        .branch(dptree::case![Command::Tail(n)].endpoint(tail_handler))
        .branch(dptree::case![Command::Help].endpoint(help_handler));

    let (tx, mut rx) = channel(10);
    let mut watcher = notify::recommended_watcher(move |res| match res {
        Ok(event) => {
            if let Err(e) = tx.clone().blocking_send(event) {
                eprintln!("Failed to send event: {:?}", e);
            }
        }
        Err(e) => eprintln!("watch error: {:?}", e),
    })?;
    watcher.watch(Path::new(&config.sms.path), RecursiveMode::NonRecursive)?;

    let app = Box::leak(Box::new(
        Dispatcher::builder(bot.clone(), cmd_handler)
            .enable_ctrlc_handler()
            .build(),
    ));
    // Spawn the dispatcher
    tokio::spawn(app.dispatch());

    println!("Watching for new SMS files in {}", config.sms.path);

    // Handle file events
    while let Some(e) = rx.recv().await {
        if let notify::EventKind::Create(CreateKind::File) = e.kind {
            if let Some(path_buf) = e.paths.first().cloned() {
                let bot = bot.clone();
                let admin_id = config.bot.admin_id;
                tokio::spawn(async move {
                    let mut file = File::open(&path_buf).await.expect("Failed to open file");
                    let mut contents = String::new();
                    if let Err(e) = file.read_to_string(&mut contents).await {
                        eprintln!("Failed to read file: {:?}", e);
                    } else if let Err(e) = bot
                        .send_message(ChatId(admin_id), highlight_sms_codes(&contents))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await
                    {
                        eprintln!("Failed to send message: {:?}", e);
                    }
                    if let Err(e) = tokio::fs::remove_file(&path_buf).await {
                        eprintln!("Failed to delete file: {:?}", e);
                    }
                });
            }
        }
    }

    Ok(())
}

async fn tail_handler(bot: Bot, message: Message, command: Command) -> ResponseResult<()> {
    let config = CURRENT_CONFIG.get().unwrap();
    if let Command::Tail(n_str) = command {
        // Parse N
        let n: usize = n_str.parse().unwrap_or(50);

        // Read the last N lines from history_path
        match read_last_n_lines(&config.sms.history_path, n).await {
            Ok(lines) => {
                let lines_vec: Vec<&str> = lines.lines().collect();
                for chunk in lines_vec.chunks(50) {
                    let chunk_str = chunk.join("\n");
                    let sent = bot
                        .send_message(message.chat.id, format!("```\n{}\n```", chunk_str))
                        .parse_mode(ParseMode::MarkdownV2)
                        .await;
                    if let Err(e) = sent {
                        eprintln!("Failed to send message: {:?}", e);
                    }
                }
            }
            Err(e) => {
                bot.send_message(message.chat.id, format!("Error: {}", e))
                    .await?;
            }
        }
    }

    Ok(())
}

async fn help_handler(bot: Bot, message: Message) -> ResponseResult<()> {
    bot.send_message(message.chat.id, Command::descriptions().to_string())
        .await?;
    Ok(())
}

async fn read_last_n_lines<P: AsRef<Path>>(
    filename: P,
    n: usize,
) -> Result<String, std::io::Error> {
    read_tail(File::open(filename).await?, n).await
}

async fn read_tail<R: AsyncRead + AsyncSeek + Unpin>(
    mut reader: R,
    n: usize,
) -> std::io::Result<String> {
    if n == 0 {
        return Ok(String::new());
    }
    let end = reader.seek(std::io::SeekFrom::End(0)).await?;
    let mut pos = end;
    let mut remaining = n;
    let mut block = [0; 1024];

    // Only scan the unvisited bytes. A final newline terminates the last
    // record and must not count as a separate, empty record.
    'scan: while pos > 0 {
        let len = pos.min(block.len() as u64) as usize;
        pos -= len as u64;
        reader.seek(std::io::SeekFrom::Start(pos)).await?;
        reader.read_exact(&mut block[..len]).await?;
        for i in (0..len).rev() {
            let after = pos + i as u64 + 1;
            if block[i] == b'\n' && after != end {
                remaining -= 1;
                if remaining == 0 {
                    pos = after;
                    break 'scan;
                }
            }
        }
    }

    reader.seek(std::io::SeekFrom::Start(pos)).await?;
    let mut bytes = Vec::new();
    reader.take(end - pos).read_to_end(&mut bytes).await?;
    // Telegram MarkdownV2 preformatted blocks only escape these two characters.
    Ok(String::from_utf8_lossy(&bytes)
        .replace('\\', "\\\\")
        .replace('`', "\\`"))
}

fn escape_markdown(contents: &str) -> String {
    contents
        .replace("\\", "\\\\")
        .replace("*", "\\*")
        .replace("_", "\\_")
        .replace("[", "\\[")
        .replace("]", "\\]")
        .replace("`", "\\`")
        .replace("~", "\\~")
        .replace(">", "\\>")
        .replace("<", "\\<")
        .replace("(", "\\(")
        .replace(")", "\\)")
        .replace("#", "\\#")
        .replace("+", "\\+")
        .replace("-", "\\-")
        .replace("=", "\\=")
        .replace("|", "\\|")
        .replace("{", "\\{")
        .replace("}", "\\}")
        .replace(".", "\\.")
        .replace("!", "\\!")
}

/// Escape auth codes in the SMS message with monospace font
fn highlight_sms_codes(contents: &str) -> String {
    let contents = escape_markdown(contents);
    // Use regex to find 6-8 digit numbers
    let re = regex::Regex::new(r"\d{4,8}").expect("Invalid regex pattern");

    // Replace each auth code with monospace formatting
    re.replace_all(&contents, |caps: &regex::Captures| {
        format!("`{}`", &caps[0])
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::read_tail;
    use std::io::Cursor;

    #[tokio::test]
    async fn tail_handles_empty_files_and_final_newlines() {
        for (input, count, expected) in [
            ("", 3, ""),
            ("a\nb", 0, ""),
            ("a\nb", 1, "b"),
            ("a\nb\n", 1, "b\n"),
            ("a\n\nb\n", 2, "\nb\n"),
            ("a\nb", usize::MAX, "a\nb"),
        ] {
            assert_eq!(
                read_tail(Cursor::new(input), count).await.unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    async fn tail_scans_partial_blocks_without_recounting_newlines() {
        // The penultimate delimiter sits inside the first 1 KiB and the
        // final 1 KiB. A full block read on the second pass would count it twice.
        let expected = format!("{}\nlast_line_xxxxx\n", "雪".repeat(338));
        let input = format!("omit\n{expected}");
        assert_eq!(read_tail(Cursor::new(input), 2).await.unwrap(), expected);

        let last = format!("{}\n", "雪".repeat(341));
        let input = format!("omit\nkeep\n{last}");
        assert_eq!(
            read_tail(Cursor::new(input), 2).await.unwrap(),
            format!("keep\n{last}")
        );
    }

    #[tokio::test]
    async fn tail_preserves_punctuation_inside_code_blocks() {
        let input = "first\r\n[example.org] foo_bar `quoted` \\path\r\n";
        assert_eq!(
            read_tail(Cursor::new(input), 1).await.unwrap(),
            "[example.org] foo_bar \\`quoted\\` \\\\path\r\n"
        );
    }
}
