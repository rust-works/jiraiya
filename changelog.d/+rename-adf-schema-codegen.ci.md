- **The `adf-schema-codegen` binary is now `jiraiya-adf-schema-codegen`**: regenerate
  the ADF schema table with `cargo run --bin jiraiya-adf-schema-codegen`. The old name
  clashed with omni-dev's binary of the same name, so `cargo install --path .` refused
  to install jiraiya alongside omni-dev.
