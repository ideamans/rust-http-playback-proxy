use crate::traits::{FileSystem, RealFileSystem};
use crate::types::Inventory;
use crate::utils::get_port_or_default;
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::sync::Arc;

mod ghost_forwarder;
mod proxy;
pub mod request_log;
mod signal_handler;
mod tests;
pub mod transaction;

#[cfg(test)]
mod transaction_tests;

#[cfg(test)]
mod inventory_tests;

#[cfg(test)]
mod accuracy_tests;

pub async fn run_playback_mode(
    port: Option<u16>,
    inventory_dir: PathBuf,
    full_throttle: bool,
    passthrough: bool,
    request_log: Option<PathBuf>,
) -> Result<()> {
    let port = get_port_or_default(port)?;

    println!("Starting playback mode on port {}", port);
    println!("Inventory directory: {:?}", inventory_dir);
    if full_throttle {
        println!("Full throttle mode: timing control disabled");
    }
    if passthrough {
        println!("Passthrough mode: unmatched requests will be forwarded to real servers");
    }
    if let Some(path) = &request_log {
        println!("Request log: {:?}", path);
    }

    // Load inventory
    let file_system = Arc::new(RealFileSystem);
    let inventory = load_inventory(&inventory_dir, file_system.clone()).await?;

    println!(
        "Loaded {} resources from inventory",
        inventory.resources.len()
    );

    // Convert resources to transactions
    let transactions = transaction::convert_resources_to_transactions(
        &inventory,
        &inventory_dir,
        file_system.clone(),
    )
    .await?;

    println!("Created {} transactions", transactions.len());

    proxy::start_playback_proxy::<RealFileSystem>(
        port,
        transactions,
        full_throttle,
        passthrough,
        request_log,
    )
    .await
}

pub async fn load_inventory<F: FileSystem>(
    inventory_dir: &Path,
    file_system: Arc<F>,
) -> Result<Inventory> {
    let inventory_path = inventory_dir.join("index.json");
    let inventory_content = file_system.read_to_string(&inventory_path).await?;
    let inventory: Inventory = serde_json::from_str(&inventory_content)?;
    Ok(inventory)
}
