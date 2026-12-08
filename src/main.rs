use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

use abc_product::{AbcProduct, BarcodeWrapper, products_by_barcode_wrapper};
use clap::Parser;
use shopify_price_fixer::product::{match_identifiers, parse_identifiers};
use shopify_price_fixer::shopify::ShopifyController;
use shopify_price_fixer::{self as fixer, Config, UpdateListingTarget};

/// Reads export identifiers from a newline-separated file.
///
/// Blank lines are ignored and repeated identifiers are collapsed. Each line is
/// parsed as a GTIN when possible, otherwise it is treated as an ABC SKU.
///
/// # Arguments
/// * `file` - The path to the export identifiers file.
///
/// # Returns
/// The unique GTIN or SKU identifiers from the file.
///
/// # Errors
/// Returns an [`std::io::Error`] if the file cannot be read.
fn fetch_export_identifiers(file: &PathBuf) -> Result<HashSet<BarcodeWrapper>, std::io::Error> {
    let text = fs::read_to_string(file)?;
    Ok(parse_identifiers(&text))
}

/// Synchronizes ABC products to their matching Shopify listings.
///
/// ABC is the source of truth, so a matched Shopify variant is updated when its
/// inventory quantity, list price, unit cost, or weight differs from ABC.
/// Products without a matching Shopify listing are returned instead of updated.
///
/// # Arguments
/// * `config` - The Shopify API configuration.
/// * `sync_products` - ABC products keyed by SKU, usually the identifiers that
///   matched the requested export list.
///
/// # Returns
/// The barcodes of ABC products that could not be matched to a Shopify variant.
///
/// # Errors
/// Returns a message if the Shopify catalog cannot be fetched or an update
/// request fails wholesale. Individual mutation rejections are reported to
/// stderr and do not abort the remaining updates.
async fn handle_shopify_target(
    config: &Config,
    sync_products: impl IntoIterator<Item = (String, AbcProduct)>,
) -> Result<HashSet<BarcodeWrapper>, String> {
    let mut shopify_controller = ShopifyController {
        business_url: config.business_url.to_string(),
        api_version: config.api_version.to_string(),
        shopify_access_token: config.shopify_access_token.to_string(),
        products_by_barcode: HashMap::new(),
        location_id: config.location_id.to_string(),
    };
    shopify_controller.fetch_products("").await?;

    let mut missing = HashSet::new();
    let mut outdated = Vec::new();
    for (sku, abc_product) in sync_products.into_iter() {
        let wrapper = match abc_product.upcs().last() {
            Some(g) => BarcodeWrapper::from(g),
            None => BarcodeWrapper::from(sku),
        };
        let Some((_, shopify_variant)) = shopify_controller.products_by_barcode.get(&wrapper)
        else {
            missing.insert(wrapper);
            continue;
        };

        if !shopify_variant.matches_abc_product(&abc_product) {
            outdated.push(abc_product);
        }
    }

    for (product, reason) in shopify_controller.update(&outdated).await? {
        eprintln!("FAILED TO UPDATE {}: {reason}", product.sku());
    }

    Ok(missing)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = fixer::Cli::parse();
    let item_data_path = cli.item_data;
    let posted_data_path = cli.posted_data;

    // Something is probably very wrong if the binary has no parent directory, but if it doesn't,
    // switch everything to use the current working directory to be safe(r)
    let parent_dir = match std::env::current_exe()?.parent() {
        Some(p) => p.to_owned(),
        None => PathBuf::from("."),
    };

    // Attempt to remove any existing log files. If no logs exist, ignore the resulting error
    let _ = fs::remove_dir_all(parent_dir.join("logs"));

    let abc_products = AbcProduct::from_db_export(&item_data_path, &posted_data_path)?;
    let export_identifiers = fetch_export_identifiers(&cli.export_identifiers)?;
    let abc_products_by_barcode_wrapper = products_by_barcode_wrapper(&abc_products);
    let matches = match_identifiers(&abc_products_by_barcode_wrapper, &export_identifiers);

    let logs_dir = parent_dir.join("logs");
    fs::create_dir_all(&logs_dir)?;

    if !matches.missing.is_empty() {
        let contents: String = matches
            .missing
            .iter()
            .map(|identifier| format!("{identifier}\n"))
            .collect();
        fs::write(logs_dir.join("missing-identifiers.txt"), contents)?;
        for identifier in &matches.missing {
            eprintln!("MISSING IDENTIFIER: {identifier}");
        }
    }

    if !matches.duplicates.is_empty() {
        let contents = format!("{:#?}\n", matches.duplicates);
        fs::write(logs_dir.join("duplicate-gtins.txt"), contents)?;
        for (gtin, products) in &matches.duplicates {
            eprintln!(
                "DUPLICATE GTIN: {gtin} is shared by {} ABC products",
                products.len()
            );
        }
    }

    let acceptable_products = matches.matched;

    if let fixer::ExportTargetOption::Shopify = cli.target {
        let config = Config::read()?;
        let missing = handle_shopify_target(&config, acceptable_products).await?;
        if !missing.is_empty() {
            let contents: String = missing
                .iter()
                .map(|identifier| format!("{identifier}\n"))
                .collect();
            fs::write(logs_dir.join("missing-shopify-listings.txt"), contents)?;
            for identifier in &missing {
                eprintln!("NO SHOPIFY LISTING: {identifier}");
            }
        }
    }

    Ok(())
}
