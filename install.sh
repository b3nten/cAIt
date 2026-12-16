cargo build --release && rm -rf ~/.bin/cait && cp target/release/cait ~/.bin/cait && cait server down && echo installed
