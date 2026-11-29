# slack-home

A ZeroClaw tool plugin. Its tool `slack_home_publish` publishes a Slack App Home tab (`views.publish`) with sections the agent builds. It can reach `slack.com` only, and needs the Slack bot token in its config.

Build it and install it (osom's `scripts/osom-server-zeroclaw.sh` does both):

```sh
cargo build --release --target wasm32-wasip2      # in this folder
cp target/wasm32-wasip2/release/slack_home.wasm .
zeroclaw plugin install .                         # the first time
zeroclaw plugin update slack-home --from .        # after a change: keeps its token and settings
```

`cargo test` runs its native tests.
