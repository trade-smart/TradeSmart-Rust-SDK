# The login command

TradeSmart access tokens are valid until the **next 06:00 IST**, so you log in once per trading day. The `tradesmart`
command does it in your browser and saves the day's token where `AsyncTradeSmart::from_env` and
`TradeSmart::from_env` find it, so your programs need no keys in their code. It saves the same file as every other
TradeSmart SDK's login command: a login made with any of them serves all.

## Install

```sh
cargo install tradesmart-cli
```

This installs the `tradesmart` program (the crate is `tradesmart-cli`; its code is the library's `tradesmart::cli`
module, feature `cli`). Before the first login, generate an API key on the TradeSmart web platform with the Redirect URL
`http://127.0.0.1:8080/callback`; see [Getting started](getting-started.md#1-get-api-access).

## Commands

```sh
tradesmart login        # the default: log in in the browser and save the token
tradesmart token-path   # print the token file path
tradesmart logout       # delete the saved token (--forget-keys: also the saved keys)
tradesmart login --sandbox   # the same in TradeSmart's sandbox (also token-path and logout)
tradesmart --help       # every option
```

Without a command (or when the first argument is an option), `tradesmart` runs `login`. An option takes its value as
`--option VALUE` or `--option=VALUE`; the last one given wins.

## What `login` does

1. It finds your **client id** (`--client-id`, else `TRADESMART_CLIENT_ID`, else it asks; with `--sandbox` the variables are `TRADESMART_SANDBOX_CLIENT_ID`, `TRADESMART_SANDBOX_APP_KEY` and `TRADESMART_SANDBOX_SECRET_KEY`), your **App Key**
   (`--app-key`, else `TRADESMART_APP_KEY`, else the saved keys, else it asks) and your **Secret key**
   (`TRADESMART_SECRET_KEY`, else the saved keys, else it asks). A key prompt does not echo what you type when standard
   input is a terminal; otherwise it warns once that the input may show. On a first login (no saved login and no saved
   keys) the client id prompt also shows where to open a TradeSmart account.
2. It opens the TradeSmart login page in your browser (with `xdg-open`, `open`, or on Windows the system's own
   `%SystemRoot%\System32\rundll32.exe`) and always prints the page's address too, for a machine without a browser. The address carries your App Key
   as `client_id`, by the API's design.
3. It listens on `http://127.0.0.1:8080/callback` for up to **120 seconds** for the redirect that follows your login. The
   first redirect with a code wins; a later one is answered "Login already received" and never used. On Windows the
   command holds the port for itself alone (`SO_EXCLUSIVEADDRUSE`), so no other program can listen on it beside the
   command and receive the redirect.
4. If no redirect arrives in time, the port is already taken by another program (then no browser is opened, since the
   redirect would reach that program), or you passed `--no-browser`, it asks you to paste the `code` from the address
   bar, or the whole redirect address. On Windows "taken" also covers a port used moments ago (its closed connections
   block an exclusive bind for a few minutes) and a port in a range Windows reserves (Hyper-V, WSL or Docker;
   `netsh interface ipv4 show excludedportrange protocol=tcp` lists them): the message says so; wait and retry, or
   register a Redirect URL with another port and pass `--port`.
5. It exchanges the code for a token **once**; the code is single-use, so a failed exchange is never retried.
6. **Account check:** TradeSmart's login has no `state` parameter, so any page could deliver a code. A token issued to
   another account than the client id you gave (letter case ignored) is never saved: the command says so and exits
   with 1.
7. It saves the token, prints your name, your client id and the token's expiry (IST), and then saves the keys you typed
   (see [Saved keys](#saved-keys)).

## Options

| Option | Commands | Meaning |
| --- | --- | --- |
| `--token-file PATH` | all | The token file to use instead of `TRADESMART_TOKEN_FILE` (with `--sandbox`: `TRADESMART_SANDBOX_TOKEN_FILE`) or the per-user default. A leading `~` is your home folder; a relative path is made absolute, so the printed hints work from any folder. |
| `--client-id ID` | `login` | Your TradeSmart client id (else `TRADESMART_CLIENT_ID`, else a prompt; with `--sandbox`: `TRADESMART_SANDBOX_CLIENT_ID`). |
| `--app-key KEY` | `login` | Your app's App Key. Prefer `TRADESMART_APP_KEY` (with `--sandbox`: `TRADESMART_SANDBOX_APP_KEY`) or the prompt: other local users can see command lines. |
| `--port PORT` | `login` | The port of the redirect address `http://127.0.0.1:PORT/callback`, 1 to 65535 (default 8080). It must match the Redirect URL registered with TradeSmart. |
| `--listen-host IP` | `login` | The IPv4 address the redirect server listens on (default `127.0.0.1`, this computer only). An IPv6 address or a name is refused. Meant for a container: `0.0.0.0` with the port published to the host's loopback only (`-p 127.0.0.1:8080:8080`). Any address other than a loopback one prints a warning, since anyone who can reach it could deliver a code; the redirect address stays `http://127.0.0.1:PORT/callback`. |
| `--no-browser` | `login` | Do not open a browser or listen: print the address and ask for the code. |
| `--no-save-keys` | `login` | Do not save the keys typed at the prompt or given with `--app-key`. |
| `--sandbox` | all | Work in the TradeSmart sandbox: its login page, `sandbox-token.json`, `sandbox-credentials.json` and the `TRADESMART_SANDBOX_*` variables (also `token-path` and `logout`; `TRADESMART_ENVIRONMENT=sandbox` does the same). See [The sandbox](sandbox.md). |
| `--forget-keys` | `logout` | Also remove the saved keys: of `--client-id` only, or of every client id. |
| `--client-id ID` | `logout` | With `--forget-keys` only: forget the keys of this client id. Without `--forget-keys`, or blank, it is a usage error and nothing is removed. |

## The redirect server

The server answers only `GET /callback` with a `code` (any other path is "Not found."), and only a request whose `Host`
names this computer's loopback (`127.0.0.1`, `localhost`, `[::1]`) or the `--listen-host` address, and that your
browser made as a page load (a request marked as an image, a script or a fetch from a web page is refused). A refused
request never uses up the code, and the command prints one line per kind of refusal. Each connection is served on its
own, so an idle connection a browser opens first cannot delay the redirect; a connection that sends nothing is closed
after 10 seconds. Nothing is logged: the request holds the code. The server stops, with every connection, before the
command goes on.

## Files

| File | What it holds |
| --- | --- |
| The token file: `$XDG_CONFIG_HOME/tradesmart/token.json` (else `~/.config/tradesmart/token.json`); on Windows `%APPDATA%\tradesmart\token.json`; or `TRADESMART_TOKEN_FILE`, or `--token-file` | The client id, the token, when it was issued and when it expires. |
| `credentials.json` beside the token file | The saved keys, per client id (see below). |
| `sandbox-token.json` and `sandbox-credentials.json` (with `--sandbox`) | The sandbox's own login and keys, in the production default's folder (the token file) and beside the token file in use (the keys); `sandbox-token.json` holds `"environment": "sandbox"`. |

Both are written atomically and readable only by you: mode 0600 in a 0700 folder on Linux and macOS (a file of another
user or open to others is refused when read), an owner-only access list on Windows. On Windows the new file's access
list is read back before anything is written to it: on a drive that cannot restrict access (FAT32 or exFAT, such as
a USB stick or an SD card) the save fails, naming the folder ("this folder's drive cannot restrict access to the file
to you; choose another location"), the new file is removed (a folder the save created stays, empty), and the command exits with 1 for the token file or warns
for the saved keys (asked for again at the next login). On Linux and macOS, an existing
folder that group or others can write to (they could replace the saved files) is named in a warning before the login is
saved and left as it is: restrict it with `chmod 700`. On Windows, reading a token or saved-keys file whose access list
lets Everyone, Users or Authenticated Users read it (one written by another program, or kept in a shared folder) logs a
`WARN` on the `tradesmart` target, and so does one whose access list cannot be read (the warning names the file only);
the file is still used, and the next login rewrites the token file readable only by you. When you use a token file other than the default, the command prints how to set `TRADESMART_TOKEN_FILE` in your
shell so that `from_env` finds it. `tradesmart token-path` prints the file in use.

## Saved keys

So that the daily login asks only for the browser step, the App Key and Secret key you type at the prompt (or give with
`--app-key`) are saved after a successful login, per client id, in `credentials.json` beside the token file. Keys from
`TRADESMART_APP_KEY` and `TRADESMART_SECRET_KEY` are never saved; `--no-save-keys` saves nothing. The file is **not
encrypted**: whoever can read it can read the keys. The next login says which keys it took from the file.

- `tradesmart logout --forget-keys --client-id ID` forgets one client id's keys; `tradesmart logout --forget-keys`
  removes the whole file.
- A login that fails with saved keys says that they were used and how to forget them; it never retries.
- A `credentials.json` that is not a saved-keys file is refused (its content is never shown) and never overwritten.
- A `credentials.json` that is a symbolic link to another environment's saved keys (a file named
  `<environment>-credentials.json`) is refused before anything is read or sent; each environment keeps its own keys. A
  link to any other name is followed.

## The sandbox

`tradesmart login --sandbox` logs in to TradeSmart's test environment instead of your live account. The first line it
prints is `SANDBOX: logging in to the TradeSmart sandbox (UAT), not your live account.` and it also
prints `Logged in to the SANDBOX as <NAME> (<ID>).`. It reads only the `TRADESMART_SANDBOX_*` variables and keeps
its own files: `sandbox-token.json` (which holds `"environment": "sandbox"`) in the per-user folder of the default
`token.json`, and `sandbox-credentials.json` beside the token file in use.
`--sandbox` conflicts with `TRADESMART_ENVIRONMENT=production` (exit code 2), and the command never saves over or
removes a file that holds the other environment's login. [The sandbox](sandbox.md) has the whole story.

## Exit codes and output

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | The login failed (no code, the exchange refused, the account check, the token could not be saved), it was cancelled, or `logout` refused to remove the other environment's login. |
| 2 | A usage or configuration error: an unknown option or argument, an option without its value, a bad `--port` or `--listen-host`, `logout --client-id` without `--forget-keys` or blank, an invalid `--token-file` (or `TRADESMART_TOKEN_FILE`, or no home folder to find the default), a missing or blank client id, App Key or Secret key, a `TRADESMART_ENVIRONMENT` that is not `production` or `sandbox` or that conflicts with `--sandbox`, a token file that holds the other environment's login (`login`), a `TRADESMART_*` variable that is not valid text, an unusable saved-keys file, a `credentials.json` that links to another environment's saved keys, or the login's settings refused before anything is sent. |

The command never prints the access token, the Secret key, the checksum or the login code. Ctrl+C at a prompt, during
the wait or during the exchange of the code ends the command with "Cancelled." (written once) and exit code 1, with
your terminal's echo restored. Once the code has been exchanged, Ctrl+C no longer stops it: the command finishes
(saving the token and keys unless the account check or the save itself fails) and exits with its own code.

## In a container

The repository's `compose.yaml` has a `login` service for the Docker development setup: it publishes port 8080 to the
host's loopback only and saves the login in the volume the other TradeSmart SDKs' Docker setups share.

```sh
docker compose run --rm --service-ports login
```

For the [sandbox](sandbox.md), add `--sandbox` (with your sandbox user id):

```sh
docker compose run --rm --service-ports login --sandbox --client-id YOUR_SANDBOX_USER_ID
```

The container sees only the variables the compose file passes to it; the `login` service passes
`TRADESMART_ENVIRONMENT` and the sandbox client id, App Key, Secret Key and access token variables (when set on your
machine), as well as the production client id, App Key and Secret Key. A token-file variable names a path inside the
container, so leave `TRADESMART_TOKEN_FILE` and `TRADESMART_SANDBOX_TOKEN_FILE` unset for the Docker login (the token
goes to the Docker volume). Without those sandbox variables (or saved sandbox keys in the volume) the command asks for
the sandbox App Key and Secret Key (the prompts start with `Sandbox`); its first line says `SANDBOX:` when it runs in
the sandbox.

Only the `login` service passes `TRADESMART_ENVIRONMENT` and the sandbox variables. In the other services (`dev`,
`live`, ...), select the sandbox in the config (`config.environment = Some(Environment::Sandbox)`), pass `--sandbox` to
`logout` and `token-path`, or add `-e TRADESMART_ENVIRONMENT` (and the sandbox variables, such as
`-e TRADESMART_SANDBOX_CLIENT_ID`) to `docker compose run`.

In a container of your own, run `tradesmart login --listen-host 0.0.0.0` with the port published to `127.0.0.1` only
(`-p 127.0.0.1:8080:8080`), and open the printed address in the host's browser.

## From your own program

To log in from your own program instead (a server that receives the redirect itself), use `login_url()` and
`generate_session(code)` on the client; see [Getting started](getting-started.md#3-log-in-once-a-day). Keep the
command's protections there too: the account check, a short timeout per connection, and the first code wins.
