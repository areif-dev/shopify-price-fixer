use std::collections::{HashMap, HashSet};

use abc_product::Mass;
use abc_product::{AbcProduct, BarcodeWrapper};
use bigdecimal::BigDecimal;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{FailedUpdate, FailureReason, UpdateListingTarget};

const EXPORT_QUERY: &str = r#"
query GetProductData($after: String, $query: String) {
  products(first: 20, after: $after, query: $query) {
    edges {
      node {
        id
        title
        description
        vendor
        tags
        media(first: 50) {
          edges {
            node {
              id
              mediaContentType
              alt
              ... on MediaImage {
                image {
                  url
                  altText
                  width
                  height
                }
              }
            }
          }
          pageInfo {
            hasNextPage
            endCursor
          }
        }
        metafields(first: 3, keys: ["catalyst.departments", "catalyst.subcategories", "catalyst.categories"]) {
          nodes {
            namespace
            key
            value
          }
          pageInfo {
            hasNextPage
            endCursor
          }
        }
        variants(first: 100) {
          edges {
            node {
              id
              price
              inventoryQuantity
              sku
              barcodes(first: 10) {
                edges {
                  node {
                    value
                  }
                }
                pageInfo {
                  hasNextPage
                  endCursor
                }
              }
              inventoryItem {
                id 
                unitCost {
                  amount
                }
                measurement {
                  weight {
                    value
                    unit
                  }
                }
              }
            }
          }
          pageInfo {
            hasNextPage
            endCursor
          }
        }
      }
    }
    pageInfo {
      hasNextPage
      endCursor
    }
  }
}
"#;

#[derive(Debug)]
pub struct ShopifyResponse {
    pub products: Vec<ShopifyProduct>,
    pub end_cursor: Option<String>,
}

impl<'de> Deserialize<'de> for ShopifyResponse {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let product_nodes =
            edge_nodes(&value, "/data/products/edges").map_err(serde::de::Error::custom)?;
        let products = product_nodes
            .into_iter()
            .map(ShopifyProduct::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(serde::de::Error::custom)?;
        let has_next: bool = decode(&value, "/data/products/pageInfo/hasNextPage")
            .map_err(serde::de::Error::custom)?;
        let raw_curser: String = decode(&value, "/data/products/pageInfo/endCursor")
            .map_err(serde::de::Error::custom)?;
        let end_cursor = match (has_next, raw_curser.trim().is_empty()) {
            (_, true) => None,
            (false, _) => None,
            _ => Some(raw_curser),
        };
        Ok(Self {
            products,
            end_cursor,
        })
    }
}

fn decode<T: serde::de::DeserializeOwned>(value: &Value, pointer: &str) -> Result<T, String> {
    let selected = value
        .pointer(pointer)
        .ok_or(format!("Missing pointer {pointer}"))?;

    serde_json::from_value(selected.clone())
        .map_err(|e| format!("Failed to parse {value:?} due to {e:?}"))
}

fn edge_nodes<'a>(value: &'a Value, pointer: &str) -> Result<Vec<&'a Value>, String> {
    let edges = value
        .pointer(pointer)
        .and_then(Value::as_array)
        .ok_or(format!("Expected edges array: {pointer}"))?;

    edges
        .iter()
        .enumerate()
        .map(|(index, edge)| {
            edge.get("node")
                .filter(|node| !node.is_null())
                .ok_or(format!("Missing node at {pointer}/{index}"))
        })
        .collect()
}

/// Formats the `userErrors` of a Shopify mutation response into human-readable
/// messages, falling back to the raw entry when no `message` field is present.
fn user_error_messages(errors: &[Value]) -> Vec<String> {
    errors
        .iter()
        .map(|error| match error["message"].as_str() {
            Some(message) => format!("{message} ({error})"),
            None => error.to_string(),
        })
        .collect()
}

fn text_list_metafield(product: &Value, key: &str) -> Result<Vec<String>, String> {
    let fields = product
        .pointer("/metafields/nodes")
        .and_then(Value::as_array)
        .ok_or(String::from("Missing metafields.nodes"))?;

    let field = fields.iter().find(|field| {
        field["namespace"].as_str() == Some("catalyst") && field["key"].as_str() == Some(key)
    });

    match field {
        // An unset metafield becomes an empty list.
        None => Ok(Vec::new()),
        Some(field) => {
            let raw = field["value"]
                .as_str()
                .ok_or(format!("Expected string for {key}"))?;

            serde_json::from_str(raw).map_err(|e| format!("{e:?} Invalid text list: {key}"))
        }
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct ShopifyProduct {
    pub id: String,
    pub title: String,
    pub description: String,
    pub vendor: String,
    pub tags: Vec<String>,
    pub media: Vec<ShopifyMedia>,
    pub variants: Vec<ShopifyProductVariant>,
    pub departments: Vec<String>,
    pub categories: Vec<String>,
    pub subcategories: Vec<String>,
}

impl TryFrom<&serde_json::Value> for ShopifyProduct {
    type Error = String;
    fn try_from(value: &serde_json::Value) -> Result<Self, Self::Error> {
        let media_nodes = edge_nodes(value, "/media/edges")?;
        let media: Vec<ShopifyMedia> = media_nodes
            .into_iter()
            .map(ShopifyMedia::try_from)
            .filter_map(Result::ok)
            .collect();

        let variants_nodes = edge_nodes(value, "/variants/edges")?;
        let variants: Vec<ShopifyProductVariant> = variants_nodes
            .into_iter()
            .map(ShopifyProductVariant::try_from)
            .collect::<Result<Vec<ShopifyProductVariant>, _>>()?;
        Ok(Self {
            id: decode(value, "/id")?,
            title: decode(value, "/title")?,
            description: decode(value, "/description")?,
            vendor: decode(value, "/vendor")?,
            tags: decode(value, "/tags")?,
            media,
            variants,
            departments: text_list_metafield(value, "catalyst.departments")?,
            categories: text_list_metafield(value, "catalyst.categories")?,
            subcategories: text_list_metafield(value, "catalyst.subcategories")?,
        })
    }
}

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ShopifyMedia {
    pub id: String,
    pub media_content_type: String,
    pub alt: Option<String>,
    pub image_url: Option<String>,
}

impl TryFrom<&serde_json::Value> for ShopifyMedia {
    type Error = String;
    fn try_from(value: &serde_json::Value) -> Result<Self, Self::Error> {
        Ok(Self {
            id: decode(value, "/id")?,
            media_content_type: decode(value, "/mediaContentType")?,
            alt: decode(value, "/alt").ok(),
            image_url: decode(value, "/image/url").ok(),
        })
    }
}

#[derive(Debug, Serialize, Clone)]
pub struct ShopifyProductVariant {
    pub id: String,
    // Preserve the API's decimal string rather than using a float.
    pub price: String,
    pub quantity_available: Option<i64>,
    pub inventory_item_id: String,
    pub sku: Option<String>,
    pub barcodes: Vec<BarcodeWrapper>,
    pub mass: Option<Mass>,
    pub cost: Option<BigDecimal>,
}

impl TryFrom<&serde_json::Value> for ShopifyProductVariant {
    type Error = String;
    fn try_from(value: &serde_json::Value) -> Result<Self, Self::Error> {
        let mass = decode::<f64>(value, "/inventoryItem/measurement/weight/value")
            .ok()
            .zip(decode::<String>(value, "/inventoryItem/measurement/weight/unit").ok())
            .and_then(|(weight_value, weight_unit)| {
                format!("{weight_value} {weight_unit}").parse().ok()
            });

        let barcode_nodes = edge_nodes(value, "/barcodes/edges")?;
        let barcodes = barcode_nodes
            .into_iter()
            .map(|value| decode::<BarcodeWrapper>(value, "/value"))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            id: decode(value, "/id")?,
            price: decode(value, "/price")?,
            quantity_available: decode(value, "/inventoryQuantity")?,
            sku: decode(value, "/sku")?,
            inventory_item_id: decode(value, "/inventoryItem/id")?,
            barcodes,
            mass,
            cost: decode::<String>(value, "/inventoryItem/unitCost/amount")
                .ok()
                .and_then(|amount| amount.parse().ok()),
        })
    }
}

/// The Shopify inventory quantity that matches an ABC product's stock.
///
/// ABC stock may be fractional or negative, while Shopify inventory quantities are
/// non-negative whole units. Negative stock is treated as zero and fractional stock
/// is rounded down.
///
/// # Arguments
/// * `product` - The ABC product whose stock is converted.
///
/// # Returns
/// The whole, non-negative quantity to store in Shopify.
///
/// # Example
/// ```text
/// stock = -3.7 => 0
/// stock = 4.9  => 4
/// stock = 7.0  => 7
/// ```
pub fn abc_stock_quantity(product: &AbcProduct) -> u64 {
    product.stock().max(0.0).floor() as u64
}

impl ShopifyProductVariant {
    /// Whether this Shopify variant already reflects the ABC source of truth.
    ///
    /// Compares inventory quantity, list price, unit cost, and weight. A missing
    /// Shopify unit cost or an unparseable price counts as a mismatch so the value
    /// is refreshed from ABC. Weight is only compared when ABC supplies one, since
    /// the updater cannot clear a weight that ABC does not define.
    ///
    /// # Arguments
    /// * `abc_product` - The ABC product to compare against.
    ///
    /// # Returns
    /// [`true`] when every field ABC is responsible for already matches Shopify,
    /// or [`false`] when the listing needs to be refreshed.
    pub fn matches_abc_product(&self, abc_product: &AbcProduct) -> bool {
        let expected_quantity = i64::try_from(abc_stock_quantity(abc_product)).unwrap_or(i64::MAX);
        let quantity_matches = self.quantity_available == Some(expected_quantity);
        let price_matches = self
            .price
            .parse::<BigDecimal>()
            .is_ok_and(|price| price == abc_product.list());
        let cost_matches = self
            .cost
            .as_ref()
            .is_some_and(|cost| *cost == abc_product.cost());
        let weight_matches = abc_product
            .weight()
            .is_none_or(|weight| self.mass == Some(weight));

        quantity_matches && price_matches && cost_matches && weight_matches
    }
}

pub struct ShopifyController {
    pub business_url: String,
    pub api_version: String,
    pub shopify_access_token: String,
    pub products_by_barcode: HashMap<BarcodeWrapper, (ShopifyProduct, ShopifyProductVariant)>,
    pub location_id: String,
}

impl ShopifyController {
    fn organize_products(
        products: Vec<ShopifyProduct>,
    ) -> HashMap<BarcodeWrapper, (ShopifyProduct, ShopifyProductVariant)> {
        let mut map = HashMap::new();
        for product in products {
            for variant in product.variants.iter() {
                for barcode in variant.barcodes.iter() {
                    map.insert(barcode.clone(), (product.clone(), variant.clone()));
                }
            }
        }
        map
    }

    pub async fn fetch_products(&mut self, query: &str) -> Result<(), String> {
        let mut products = Vec::new();
        let mut end_cursor: Option<String> = None;
        loop {
            let response = self
                .shopify_query(json!({"query": EXPORT_QUERY, "variables": {"after": end_cursor, "query": query}}))
                .await
                .map_err(|e| format!("GraphQL request failed {e:?}"))?;
            let status = response.status();
            if !status.is_success() {
                return Err(format!(
                    "Shopify returned HTTP {status}. Check credentials, scopes, or rate limits."
                ));
            }
            let response_text = &response
                .text()
                .await
                .map_err(|e| format!("{e:?} no text response from Shopify"))?;
            let response: ShopifyResponse = serde_json::from_str(response_text)
                .map_err(|e| format!("{e:?} parsing ShopifyResponse"))?;
            let mut these_products = response.products;
            end_cursor = response.end_cursor;
            products.append(&mut these_products);
            if end_cursor.is_none() {
                self.products_by_barcode = Self::organize_products(products);
                return Ok(());
            };
        }
    }

    pub async fn shopify_query(
        &self,
        payload: serde_json::Value,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        client
            .post(format!(
                "https://{}/admin/api/{}/graphql.json",
                self.business_url, self.api_version
            ))
            .header("X-Shopify-Access-Token", &self.shopify_access_token)
            .header("Content-Type", "application/json")
            .body(payload.to_string())
            .send()
            .await
    }

    pub async fn update_inventory_quantities(
        &self,
        products: &[AbcProduct],
    ) -> Result<Vec<FailedUpdate>, String> {
        // https://shopify.dev/docs/api/admin-graphql/latest/mutations/inventorySetQuantities?language=graphql
        const SET_INVENTORY_QUERY: &str = r#"
            mutation inventorySetQuantities($input: InventorySetQuantitiesInput!, $idempotencyKey: String!) {
              inventorySetQuantities(input: $input) @idempotent(key: $idempotencyKey) {
                inventoryAdjustmentGroup {
                  reason
                  changes {
                    name
                    delta
                    quantityAfterChange
                  }
                }
                userErrors {
                  code
                  field
                  message
                }
              }
            }
        "#;
        let mut quantities = Vec::new();
        let mut matched: Vec<&AbcProduct> = Vec::new();
        let mut failures: Vec<FailedUpdate> = Vec::new();
        for product in products {
            let stock_guard = abc_stock_quantity(product);

            let barcode: BarcodeWrapper = product
                .upcs()
                .last()
                .map(|g| g.to_string())
                .unwrap_or(product.sku())
                .into();
            let Some((_, shopify_variant)) = self.products_by_barcode.get(&barcode) else {
                failures.push((product.clone(), FailureReason::NoListingMatch));
                continue;
            };
            matched.push(product);
            quantities.push(json!({
                "inventoryItemId": &shopify_variant.inventory_item_id,
                "changeFromQuantity": None::<i64>,
                "quantity": stock_guard,
                "locationId": &self.location_id,
            }));
        }
        // Nothing matched, so there is no mutation to send.
        if quantities.is_empty() {
            return Ok(failures);
        }
        let response = self
            .shopify_query(json!({
                "query": SET_INVENTORY_QUERY,
                "variables": {
                    "input": {
                        "name": "available",
                        "reason": "correction",
                        "quantities": quantities,
                    },
                    "idempotencyKey": &Uuid::new_v4(),
                }
            }))
            .await
            .map_err(|e| {
                format!("Sending update_inventory_quantities request to shopify: {e:?}")
            })?;
        let response_text = response
            .text()
            .await
            .map_err(|e| format!("Fetching shopify response text: {e:?}"))?;
        let value: serde_json::Value = serde_json::from_str(&response_text).map_err(|e| {
            format!("Parsing shopify response text: {e:?}. Response: {response_text}")
        })?;
        let errors = value
            .pointer("/data/inventorySetQuantities/userErrors")
            .ok_or(format!(
                "Shopify response missing userErrors section in update_inventory_quantities. Response: {value}"
            ))?
            .as_array()
            .ok_or(format!(
                "update_inventory_quantities response has unexpected format for userErrors. Response: {value}"
            ))?;
        let messages = user_error_messages(errors);
        if !messages.is_empty() {
            // The mutation is all-or-nothing and its user errors cannot be
            // attributed to individual quantities, so every matched product
            // carries the same rejection.
            let rejection = FailureReason::Rejected { messages };
            failures.extend(
                matched
                    .into_iter()
                    .map(|product| (product.clone(), rejection.clone())),
            );
        }
        Ok(failures)
    }

    /// Updates each variant's list price, unit cost, and weight to match the ABC data.
    ///
    /// The mutation is scoped to a single product, so variant updates are grouped by
    /// the product each matched variant belongs to. Only the fields provided are changed;
    /// anything omitted is left untouched.
    ///
    /// https://shopify.dev/docs/api/admin-graphql/latest/mutations/productVariantsBulkUpdate
    pub async fn update_product_weights_cost_list(
        &self,
        products: &[AbcProduct],
    ) -> Result<Vec<FailedUpdate>, String> {
        const SET_PRICING_QUERY: &str = r#"
            mutation productVariantsBulkUpdate($productId: ID!, $variants: [ProductVariantsBulkInput!]!) {
              productVariantsBulkUpdate(productId: $productId, variants: $variants, allowPartialUpdates: false) {
                product {
                  id
                }
                productVariants {
                  id
                  price
                }
                userErrors {
                  field
                  message
                }
              }
            }
        "#;

        /// The ABC products whose variants are updated in one Shopify product
        /// mutation, along with the mutation payloads for those variants.
        struct VariantBatch {
            variants: Vec<Value>,
            abc_products: Vec<AbcProduct>,
        }

        let mut variants_by_product: HashMap<String, VariantBatch> = HashMap::new();
        let mut failures: Vec<FailedUpdate> = Vec::new();
        for product in products {
            let barcode: BarcodeWrapper = product
                .upcs()
                .last()
                .map(|g| g.to_string())
                .unwrap_or(product.sku())
                .into();
            let Some((shopify_product, shopify_variant)) = self.products_by_barcode.get(&barcode)
            else {
                failures.push((product.clone(), FailureReason::NoListingMatch));
                continue;
            };

            let mut inventory_item = json!({
                "cost": product.cost().to_string(),
            });
            if let Some(weight) = product.weight() {
                // ABC reports weight in pounds.
                inventory_item["measurement"] = json!({
                    "weight": {
                        "value": weight.as_pounds(),
                        "unit": "POUNDS",
                    }
                });
            }

            let batch = variants_by_product
                .entry(shopify_product.id.clone())
                .or_insert_with(|| VariantBatch {
                    variants: Vec::new(),
                    abc_products: Vec::new(),
                });
            batch.variants.push(json!({
                "id": &shopify_variant.id,
                "price": product.list().to_string(),
                "inventoryItem": inventory_item,
            }));
            batch.abc_products.push(product.clone());
        }

        for (product_id, batch) in &variants_by_product {
            let response = self
                .shopify_query(json!({
                    "query": SET_PRICING_QUERY,
                    "variables": {
                        "productId": product_id,
                        "variants": &batch.variants,
                    }
                }))
                .await
                .map_err(|e| {
                    format!("Sending update_product_weights_cost_list request to shopify: {e:?}")
                })?;
            let response_text = response
                .text()
                .await
                .map_err(|e| format!("Fetching shopify response text: {e:?}"))?;
            let value: serde_json::Value = serde_json::from_str(&response_text).map_err(|e| {
                format!("Parsing shopify response text: {e:?}. Response: {response_text}")
            })?;
            let errors = value
                .pointer("/data/productVariantsBulkUpdate/userErrors")
                .ok_or(format!(
                    "Shopify response missing userErrors section in update_product_weights_cost_list for {product_id}. Response: {value}"
                ))?
                .as_array()
                .ok_or(format!(
                    "update_product_weights_cost_list response has unexpected format for userErrors for {product_id}. Response: {value}"
                ))?;
            let messages = user_error_messages(errors);
            if !messages.is_empty() {
                // The mutation covers one Shopify product's variants and was
                // rejected as a whole, so every ABC product in the batch
                // carries the same rejection.
                let rejection = FailureReason::Rejected { messages };
                failures.extend(
                    batch
                        .abc_products
                        .iter()
                        .cloned()
                        .map(|product| (product, rejection.clone())),
                );
            }
        }
        Ok(failures)
    }
}

impl UpdateListingTarget for ShopifyController {
    async fn update(
        &self,
        products: &[abc_product::AbcProduct],
    ) -> Result<Vec<FailedUpdate>, String> {
        let mut failures = self.update_inventory_quantities(products).await?;
        let pricing_failures = self.update_product_weights_cost_list(products).await?;

        // A product can fail in both passes (e.g. no listing match);
        // report each product's failure only once.
        let mut reported: HashSet<String> = failures
            .iter()
            .map(|(product, _)| product.sku().clone())
            .collect();
        failures.extend(
            pricing_failures
                .into_iter()
                .filter(|(product, _)| reported.insert(product.sku().clone())),
        );
        Ok(failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use abc_product::AbcProductBuilder;

    fn abc_product() -> AbcProduct {
        AbcProductBuilder::new()
            .with_sku("SKU-1")
            .with_desc("Test product")
            .with_list("1.50".parse().unwrap())
            .with_cost("0.50".parse().unwrap())
            .with_stock(1.0)
            .with_weight(Mass::from_pounds(2.0))
            .with_sale_gl(1)
            .build()
            .unwrap()
    }

    fn shopify_variant() -> ShopifyProductVariant {
        ShopifyProductVariant {
            id: "gid://shopify/ProductVariant/1".to_string(),
            price: "1.50".to_string(),
            quantity_available: Some(1),
            inventory_item_id: "gid://shopify/InventoryItem/1".to_string(),
            sku: Some("SKU-1".to_string()),
            barcodes: Vec::new(),
            mass: Some(Mass::from_pounds(2.0)),
            cost: Some("0.50".parse().unwrap()),
        }
    }

    #[test]
    fn matches_abc_product_accepts_equal_data() {
        assert!(shopify_variant().matches_abc_product(&abc_product()));
    }

    #[test]
    fn matches_abc_product_compares_decimal_values_not_scale() {
        let mut variant = shopify_variant();
        variant.price = "1.500".to_string();
        variant.cost = Some("0.5".parse().unwrap());

        assert!(variant.matches_abc_product(&abc_product()));
    }

    #[test]
    fn matches_abc_product_detects_each_tracked_field() {
        let product = abc_product();

        let mut variant = shopify_variant();
        variant.quantity_available = Some(2);
        assert!(!variant.matches_abc_product(&product));

        let mut variant = shopify_variant();
        variant.price = "1.51".to_string();
        assert!(!variant.matches_abc_product(&product));

        let mut variant = shopify_variant();
        variant.cost = Some("0.51".parse().unwrap());
        assert!(!variant.matches_abc_product(&product));

        let mut variant = shopify_variant();
        variant.mass = Some(Mass::from_pounds(3.0));
        assert!(!variant.matches_abc_product(&product));
    }

    #[test]
    fn matches_abc_product_treats_missing_shopify_cost_as_mismatch() {
        let mut variant = shopify_variant();
        variant.cost = None;

        assert!(!variant.matches_abc_product(&abc_product()));
    }

    #[test]
    fn matches_abc_product_ignores_absent_abc_weight() {
        let product = AbcProductBuilder::new()
            .with_sku("SKU-1")
            .with_desc("Test product")
            .with_list("1.50".parse().unwrap())
            .with_cost("0.50".parse().unwrap())
            .with_stock(1.0)
            .with_sale_gl(1)
            .build()
            .unwrap();

        assert!(shopify_variant().matches_abc_product(&product));
    }

    #[test]
    fn matches_abc_product_detects_missing_shopify_weight_when_abc_has_one() {
        let mut variant = shopify_variant();
        variant.mass = None;

        assert!(!variant.matches_abc_product(&abc_product()));
    }

    #[test]
    fn parses_optional_cost_and_weight_from_shopify_json() {
        let value = json!({
            "id": "gid://shopify/ProductVariant/1",
            "price": "1.50",
            "inventoryQuantity": 1,
            "sku": "SKU-1",
            "barcodes": {"edges": []},
            "inventoryItem": {
                "id": "gid://shopify/InventoryItem/1",
                "unitCost": {"amount": "0.50"},
                "measurement": {
                    "weight": {"value": 2.0, "unit": "POUNDS"}
                }
            }
        });

        let variant = ShopifyProductVariant::try_from(&value).unwrap();

        assert_eq!(variant.cost, Some("0.50".parse().unwrap()));
        assert_eq!(variant.mass, Some(Mass::from_pounds(2.0)));

        let mut without_inventory_measurements = value;
        without_inventory_measurements["inventoryItem"]
            .as_object_mut()
            .unwrap()
            .remove("unitCost");
        without_inventory_measurements["inventoryItem"]
            .as_object_mut()
            .unwrap()
            .remove("measurement");

        let variant = ShopifyProductVariant::try_from(&without_inventory_measurements).unwrap();

        assert_eq!(variant.cost, None);
        assert_eq!(variant.mass, None);
    }

    #[test]
    fn abc_stock_quantity_clamps_negative_and_floors_fractions() {
        let with_stock = |stock| {
            AbcProductBuilder::new()
                .with_sku("SKU-1")
                .with_desc("Test product")
                .with_list("1.50".parse().unwrap())
                .with_cost("0.50".parse().unwrap())
                .with_stock(stock)
                .with_sale_gl(1)
                .build()
                .unwrap()
        };

        assert_eq!(abc_stock_quantity(&with_stock(-3.7)), 0);
        assert_eq!(abc_stock_quantity(&with_stock(4.9)), 4);
        assert_eq!(abc_stock_quantity(&with_stock(7.0)), 7);
    }
}
