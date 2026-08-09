//! Command line. Shared arg shapes live here so the secret-handling rules are stated
//! once and can't drift between subcommands.

use clap::{Args, Parser, Subcommand};

#[derive(Parser, Debug)]
// long_about = None: without it clap promotes a flattened struct's doc comment into the
// top-level description, so `--help` opened with the --id-salt essay.
#[command(
    name = "discosnoop",
    version,
    about = "Discord voice → web audio",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub cmd: Option<Cmd>,

    #[command(flatten)]
    pub run: RunArgs,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Run the bot and the web server (the default with no subcommand).
    Run(RunArgs),

    /// Generate a secure random key and print it with its id.
    GenKey {
        /// Mint a management-API key instead of a push key.
        #[arg(long)]
        api: bool,
        #[command(flatten)]
        id_salt: IdSaltArg,
    },

    /// Print the id for an existing key — what an operator allow-lists.
    PrintId {
        /// Derive the management-API id instead of the push id.
        #[arg(long)]
        api: bool,
        #[command(flatten)]
        key: KeyArg,
        #[command(flatten)]
        id_salt: IdSaltArg,
    },

    /// Serve a 440 Hz tone at a slug, with no Discord. For checking the browser path.
    TestTone {
        slug: String,
        #[command(flatten)]
        run: RunArgs,
    },

    /// Drop the application's global slash commands.
    ///
    /// Global and guild commands are separate registries, so running once without
    /// GUILD_ID leaves a global set behind that shows up as duplicates. Nothing removes
    /// it later — hence this. Deliberately manual: clearing globals with a production
    /// token strips commands from every server until that instance restarts.
    ClearGlobalCommands,
}

#[derive(Args, Debug, Clone)]
pub struct RunArgs {
    /// Address to serve on.
    #[arg(long, default_value = "127.0.0.1:8081")]
    pub bind: String,

    /// Public base URL, used in the links the bot posts.
    #[arg(long)]
    pub base_url: Option<String>,

    /// Registry file. Defaults to `$STATE_DIRECTORY` or `$XDG_STATE_HOME/discosnoop`.
    #[arg(long)]
    pub registry: Option<std::path::PathBuf>,

    /// Origin allowed to embed the player from another origin — sets CORS on the page
    /// and player.js, which is what an embedding site fetches. Repeat for several, or
    /// `*` for any (no route uses credentials, and both are already public to anyone
    /// with the slug). Not needed when the embed is same-origin, e.g. a reverse proxy
    /// mounting this under the host's own domain. Off by default.
    #[arg(long = "cors-origin", value_name = "ORIGIN")]
    pub cors_origin: Vec<String>,

    /// Allow a management-API key by id (from `print-id --api`). Repeatable.
    ///
    /// With none, the API is disabled — never fail open.
    #[arg(long = "api-allow", value_name = "ID")]
    pub api_allow: Vec<String>,

    #[command(flatten)]
    pub id_salt: IdSaltArg,
}

/// A secret key.
///
/// Prefer the environment variable: a `--key` on the command line is visible to every
/// user on the box through `ps`.
#[derive(Args, Debug)]
pub struct KeyArg {
    /// The secret key. Prefer DISCOSNOOP_KEY — a key in argv is visible in `ps`.
    #[arg(long, env = "DISCOSNOOP_KEY", allow_hyphen_values = true)]
    pub key: String,
}

/// The per-deployment salt extension, shared by everything that derives ids.
///
/// One value per deployment: the server and everyone deriving ids for it must agree, or
/// pushes are rejected and printed ids are wrong. Not a secret.
#[derive(Args, Debug, Clone, Default)]
pub struct IdSaltArg {
    /// Salt extension mixed into id derivation, so the same secret yields different ids
    /// on differently-salted deployments. Not a secret; set it once and keep it —
    /// changing it invalidates every registered id.
    #[arg(
        long = "id-salt",
        env = "DISCOSNOOP_ID_SALT",
        default_value = "",
        hide_default_value = true
    )]
    pub id_salt: String,
}

/// Mint a key and print it with its id, or derive the id of an existing key.
///
/// `print-id` is what lets enrollment work without a secret ever moving: mint locally,
/// print the id, hand over the id. It is also the first thing to check when a push is
/// rejected — if this disagrees with the server's registry, the two sides disagree about
/// `--id-salt`.
pub fn gen_key(api: bool, ext: &str) -> anyhow::Result<()> {
    // 32 bytes of OS randomness as hex. `getrandom` is already in the tree (rustls), and
    // unlike /dev/urandom it also works on Windows, where screamer may well run.
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf)?;
    let key: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    print_key(&key, api, ext);
    Ok(())
}

pub fn print_id(key: &str, api: bool, ext: &str) {
    println!("{}", id_of(key, api, ext));
}

fn print_key(key: &str, api: bool, ext: &str) {
    println!("key: {key}");
    println!("id:  {}", id_of(key, api, ext));
    println!();
    println!("Keep the key secret; give the id to an admin.");
}

fn id_of(key: &str, api: bool, ext: &str) -> String {
    if api {
        discosnoop_proto::api_id_ext(key, ext)
    } else {
        discosnoop_proto::push_id_ext(key, ext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn print_id_matches_the_domain_and_salt() {
        // The round-trip an operator actually performs: mint, print, allow-list. If
        // these disagree the key can never be used, and the failure is a silent 403.
        assert_eq!(id_of("k", false, ""), discosnoop_proto::push_id("k"));
        assert_eq!(id_of("k", true, ""), discosnoop_proto::api_id("k"));
        assert_ne!(id_of("k", false, ""), id_of("k", true, ""));
        assert_ne!(id_of("k", false, ""), id_of("k", false, "sl0p"));
    }
}
