//! Real native preview worker. Build with:
//! cargo build -p crikey-plugin-sdk --example preview
//! Launch target/debug/examples/preview as a native plugin executable. The host
//! supplies CRIKEY_PLUGIN_ENDPOINT/CRIKEY_SESSION_TOKEN/CRIKEY_PLUGIN_ID.
use crikey_core::{CoreError, Result};
use crikey_plugin_sdk::{
    serve, ActionBuilder, CatalogSink, ExecuteRequest, ItemBuilder, Plugin, PluginContext, PreviewContent,
    PreviewImage, PreviewOutcome, PreviewText, PreviewValue, PreviewValueKind, Query, ServeConfig,
    SuggestionSink,
};

struct PreviewDemo {
    enabled: bool,
    prepared: bool,
    witnesses: Option<std::path::PathBuf>,
}
fn items() -> Vec<crikey_core::Item> {
    ["text", "markdown", "long", "image", "slow", "empty", "error"]
        .into_iter()
        .map(|id| {
            ItemBuilder::new(id, format!("Preview {id}"))
                .preview_deferred()
                .action(ActionBuilder::new("acknowledge", "Acknowledge").build())
                .build()
        })
        .collect()
}

impl Plugin for PreviewDemo {
    fn start(&mut self, _: &dyn PluginContext) -> Result<()> {
        // Test consumers declare an exact scratch directory in this read-only
        // package file; the installed package itself is never writable.
        self.witnesses = match std::fs::read_to_string("preview-witness-directory") {
            Ok(directory) => Some(directory.into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(CoreError::Invalid(error.to_string())),
        };
        if let Some(witnesses) = &self.witnesses {
            use std::io::Write as _;
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(witnesses.join("starts"))
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
            writeln!(log, "{}", std::process::id()).map_err(|error| CoreError::Invalid(error.to_string()))?;
        }
        Ok(())
    }
    fn stop(&mut self, _: &dyn PluginContext) -> Result<()> {
        Ok(())
    }
    fn build_catalog(&mut self, _: &dyn PluginContext, sink: &mut dyn CatalogSink) -> Result<()> {
        self.prepared = true;
        let mut catalog = items();
        if self
            .witnesses
            .as_ref()
            .is_some_and(|root| root.join("replacement-mode").exists())
        {
            catalog[0].metadata.remove("crikey.preview");
            catalog[0].description = "Catalog detail".into();
        }
        if !self.enabled {
            if let Some(root) = &self.witnesses {
                let item = &mut catalog[0];
                item.target = std::env::current_exe()
                    .map_err(|error| CoreError::Invalid(error.to_string()))?
                    .to_string_lossy()
                    .replace('%', "%25");
                item.actions[0].action_id.0 = "crikey.application.launch".into();
                item.actions[0].execution_policy = crikey_core::ExecutionPolicy::HostMediated;
                item.metadata
                    .insert("application.argument.count".into(), "2".into());
                item.metadata
                    .insert("application.argument.0".into(), "--ordinary-witness".into());
                item.metadata.insert(
                    "application.argument.1".into(),
                    root.join("ordinary-executed").to_string_lossy().into(),
                );
            }
        }
        sink.emit_batch(catalog)?;
        sink.finish()
    }
    fn suggest(
        &mut self,
        query: Query,
        context: &dyn PluginContext,
        sink: &mut dyn SuggestionSink,
    ) -> Result<()> {
        if query.text == "catalog-only" {
            return sink.finish();
        }
        self.prepared = true;
        if std::path::Path::new("collection-gate").exists() {
            if let Some(root) = &self.witnesses {
                std::fs::write(root.join("collection-started"), "")
                    .map_err(|error| CoreError::Invalid(error.to_string()))?;
                while !root.join("collection-release").exists() {
                    if context.cancellation().is_cancelled() {
                        std::fs::write(root.join("collection-cancelled"), "")
                            .map_err(|error| CoreError::Invalid(error.to_string()))?;
                        return sink.finish();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::fs::write(root.join("collection-terminal"), "")
                    .map_err(|error| CoreError::Invalid(error.to_string()))?;
            }
            return sink.finish();
        }
        if query.text == "Preview text" {
            if let Some(root) = &self.witnesses {
                std::fs::write(root.join("suggest-started"), "")
                    .map_err(|error| CoreError::Invalid(error.to_string()))?;
                while !root.join("suggest-release").exists() {
                    if context.cancellation().is_cancelled() {
                        return sink.finish();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
        let mut suggestions = items();
        if self
            .witnesses
            .as_ref()
            .is_some_and(|root| root.join("suggest-metadata").exists())
        {
            suggestions[0].metadata.remove("crikey.preview");
            suggestions[0].description = "Suggestion metadata".into();
        }
        sink.emit_batch(suggestions)?;
        sink.finish()
    }
    fn execute(&mut self, request: ExecuteRequest, _: &dyn PluginContext) -> Result<()> {
        if let Some(witnesses) = &self.witnesses {
            use std::io::Write as _;
            if !witnesses.join("preview-terminal").exists() {
                return Err(CoreError::Invalid("action overlapped preview callback".into()));
            }
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(witnesses.join("executions"))
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
            writeln!(
                log,
                "{}:{}:{}",
                std::process::id(),
                request.item.0,
                request.action.as_ref().map_or("none", |action| action.0.as_str())
            )
            .map_err(|error| CoreError::Invalid(error.to_string()))?;
            let hold = witnesses.join("action-hold");
            let release = witnesses.join("action-release");
            while hold.exists() && !release.exists() {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        Ok(())
    }
    fn supports_preview(&self) -> bool {
        self.enabled
    }
    fn preview(&mut self, item_id: &str, context: &dyn PluginContext) -> Result<PreviewOutcome> {
        if let Some(root) = &self.witnesses {
            use std::io::Write as _;
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(root.join("preview-calls"))
                .map_err(|error| CoreError::Invalid(error.to_string()))?;
            writeln!(log, "{item_id}").map_err(|error| CoreError::Invalid(error.to_string()))?;
        }
        if !self.prepared {
            return Err(CoreError::Invalid(
                "selected item belongs to an unprepared worker".into(),
            ));
        }
        if item_id == "empty" {
            return Ok(PreviewOutcome::Empty);
        }
        if item_id == "error" {
            return Err(CoreError::Invalid("demonstration preview failure".into()));
        }
        if item_id == "slow" {
            if let Some(witnesses) = &self.witnesses {
                let pid = std::process::id().to_string();
                let record = |name| {
                    std::fs::write(witnesses.join(name), &pid)
                        .map_err(|error| CoreError::Invalid(error.to_string()))
                };
                record("preview-started")?;
                let mut observed_cancel = false;
                let release = witnesses.join("preview-release");
                while !release.exists() {
                    if context.cancellation().is_cancelled() && !observed_cancel {
                        record("preview-cancelled")?;
                        observed_cancel = true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                record("preview-terminal")?;
                // Deliberately return content even after cancellation. The
                // consumer must reject it without inventing an early terminal.
                return Ok(PreviewOutcome::Content(PreviewContent {
                    text: Some(PreviewText::Plain("late speculative content".into())),
                    ..Default::default()
                }));
            }
            // This real protocol record synchronizes the conformance consumer:
            // it may cancel only after this callback has actually begun.
            context.log(crikey_plugin_sdk::LogLevel::Debug, "preview callback started");
            loop {
                if context.cancellation().is_cancelled() {
                    return Ok(PreviewOutcome::Cancelled);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let text = match item_id {
            "markdown" => PreviewText::Markdown(
                "# Native preview\n\n**Bounded markdown** without fetched assets.".into(),
            ),
            "long" => {
                use std::fmt::Write as _;
                let mut source = String::with_capacity(16 * 1024);
                source.push_str("# Scrollable native preview\n\n");
                for line in 1..=150 {
                    writeln!(source, "- **Line {line}**: bounded worker-produced content for independent preview scrolling.")
                        .expect("writing to a String cannot fail");
                }
                PreviewText::Markdown(source)
            }
            "text" | "slow" | "image" => PreviewText::Plain(format!(
                "Selected {item_id}; worker process {}",
                std::process::id()
            )),
            _ => return Ok(PreviewOutcome::Unsupported),
        };
        Ok(PreviewOutcome::Content(PreviewContent {
            text: Some(text),
            image: (item_id == "image").then(|| PreviewImage {
                width: 2,
                height: 2,
                rgba: vec![
                    255, 96, 32, 255, 32, 192, 96, 255, 32, 96, 255, 255, 240, 240, 240, 255,
                ],
            }),
            values: vec![
                PreviewValue {
                    label: "Runtime".into(),
                    value: "native Rust".into(),
                    kind: PreviewValueKind::Tag,
                },
                PreviewValue {
                    label: "Selected item".into(),
                    value: item_id.into(),
                    kind: PreviewValueKind::Text,
                },
                PreviewValue {
                    label: "Documentation".into(),
                    value: "https://github.com/yichenchong/CriKey".into(),
                    kind: PreviewValueKind::Link,
                },
            ],
        }))
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--ordinary-witness") {
        std::fs::write(args.next().expect("witness path"), "ordinary execution")
            .expect("record actual host-mediated execution");
        return;
    }
    let enabled = !std::env::args().any(|arg| arg == "--no-preview")
        && !std::path::Path::new("preview-disabled").exists();
    if let Err(error) = serve(
        &mut PreviewDemo {
            enabled,
            prepared: false,
            witnesses: None,
        },
        ServeConfig::new(
            if std::path::Path::new("collection-gate").exists() {
                "preview-gate"
            } else {
                "preview-demo"
            },
            "0.1.0",
        ),
    ) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
