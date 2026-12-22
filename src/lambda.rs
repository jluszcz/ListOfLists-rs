use anyhow::{Context, Result, anyhow};
use aws_lambda_events::s3::S3Event;
use aws_sdk_cloudfront::Client as CloudFrontClient;
use aws_sdk_cloudfront::types::{InvalidationBatch, Paths};
use aws_sdk_s3::Client as S3Client;
use jluszcz_rust_utils::{aws, lambda};
use lambda_runtime::LambdaEvent;
use list_of_lists::{APP_NAME, generator, s3util};
use log::{debug, info, warn};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::env;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, OnceCell};

const MINIFY: bool = true;

static INVALIDATION_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Configuration and AWS clients, reused across a warm container's invocations
/// so AWS config and credentials resolve once rather than every run.
struct State {
    generator_bucket: String,
    s3: S3Client,
    cloudfront: CloudFrontClient,
}

impl State {
    async fn from_env() -> Result<Self> {
        let aws_config = aws::config(None).await;

        Ok(Self {
            generator_bucket: env::var(list_of_lists::GENERATOR_BUCKET_VAR)
                .with_context(|| format!("{} is not set", list_of_lists::GENERATOR_BUCKET_VAR))?,
            s3: S3Client::new(&aws_config),
            cloudfront: CloudFrontClient::new(&aws_config),
        })
    }
}

#[tokio::main]
async fn main() -> Result<(), lambda_runtime::Error> {
    // Built on first use, not here: `lambda::run` installs the TLS provider
    // the SDK clients need.
    let state = OnceCell::new();

    lambda::run(APP_NAME, module_path!(), false, |event| {
        function(&state, event)
    })
    .await
}

async fn function(
    state: &OnceCell<State>,
    event: LambdaEvent<Value>,
) -> Result<Value, lambda_runtime::Error> {
    let State {
        generator_bucket,
        s3: s3_client,
        cloudfront: cloudfront_client,
    } = state.get_or_try_init(State::from_env).await?;

    let event: S3Event = serde_json::from_value(event.payload)?;

    let mut site_urls: Vec<String> = Vec::new();
    let mut regenerate_all = false;

    for record in event.records {
        let bucket = record.s3.bucket.name;
        let key = record.s3.object.key;
        if let (Some(bucket), Some(key)) = (bucket, key) {
            if key == generator::SITE_INDEX_TEMPLATE {
                info!("Regenerating all sites on update of {bucket}/{key}");
                regenerate_all = true;
                break;
            } else if let Some(site_url) = key.strip_suffix(".json") {
                info!("Will update {site_url} on update of {bucket}/{key}");
                site_urls.push(site_url.to_string());
            }
        }
    }

    if regenerate_all {
        site_urls = s3util::list_keys(s3_client, generator_bucket, ".json")
            .await?
            .into_iter()
            .filter_map(|k| k.strip_suffix(".json").map(String::from))
            .collect();
    }

    // Dedupe so duplicate S3 events don't trigger duplicate renders or invalidations.
    site_urls.sort();
    site_urls.dedup();

    if site_urls.is_empty() {
        return Ok(json!({}));
    }

    let ios: Vec<generator::Io> = site_urls
        .iter()
        .map(|site_url| {
            generator::Io::new(
                site_url.clone(),
                generator_bucket.clone(),
                Some(s3_client.clone()),
            )
        })
        .collect();

    // site_urls (and therefore ios) is non-empty here, and the template is
    // shared, so read it through the first site's Io.
    let template = ios[0].read_template().await?;
    let env = generator::build_environment(&template)?;

    let render_futures = site_urls.iter().zip(&ios).map(|(site_url, io)| {
        let env = &env;
        async move {
            info!("Updating {site_url}");
            generator::render_site(io, env, site_url, MINIFY).await
        }
    });
    let render_results = futures::future::join_all(render_futures).await;

    let mut rendered_sites: Vec<String> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    for (site_url, result) in site_urls.iter().zip(render_results) {
        match result {
            Ok(()) => rendered_sites.push(site_url.clone()),
            Err(err) => {
                warn!("Failed to render {site_url}: {err:#}");
                failures.push(format!("render of {site_url}"));
            }
        }
    }

    // Group rendered sites by distribution_id so we issue one invalidation per
    // distribution even if duplicate events or multiple aliases collapse onto
    // the same one. Lookups are serial because they share the cache mutex.
    let mut by_distribution: HashMap<String, Vec<String>> = HashMap::new();
    for site_url in &rendered_sites {
        match distribution_id_for_alias(cloudfront_client, site_url).await {
            Ok(Some(distribution_id)) => by_distribution
                .entry(distribution_id)
                .or_default()
                .push(site_url.clone()),
            Ok(None) => warn!("No CloudFront distribution found with alias {site_url}"),
            Err(err) => {
                warn!("CloudFront lookup failed for {site_url}: {err:#}");
                failures.push(format!("CloudFront lookup for {site_url}"));
            }
        }
    }

    let invalidation_futures = by_distribution.iter().map(|(distribution_id, sites)| {
        invalidate_distribution(cloudfront_client, distribution_id, sites)
    });
    let results = futures::future::join_all(invalidation_futures).await;
    let mut invalidation_failures = 0usize;
    for ((distribution_id, _), result) in by_distribution.iter().zip(results) {
        if let Err(err) = result {
            warn!("CloudFront invalidation failed for distribution {distribution_id}: {err:#}");
            invalidation_failures += 1;
            failures.push(format!("invalidation of distribution {distribution_id}"));
        }
    }

    info!(
        "rendered {}/{} sites; invalidated {}/{} distributions",
        rendered_sites.len(),
        site_urls.len(),
        by_distribution.len() - invalidation_failures,
        by_distribution.len(),
    );

    fail_if_any(&failures)?;
    Ok(json!({}))
}

/// Fails the invocation if any step did, once the rest have run: the function's
/// errors alarm sees only failed invocations, and Lambda's retry repeats steps
/// that are all safe to repeat.
fn fail_if_any(failures: &[String]) -> Result<()> {
    if failures.is_empty() {
        Ok(())
    } else {
        Err(anyhow!(
            "{} step(s) failed: {}",
            failures.len(),
            failures.join(", ")
        ))
    }
}

async fn invalidate_distribution(
    client: &CloudFrontClient,
    distribution_id: &str,
    sites: &[String],
) -> Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time should be after UNIX_EPOCH")
        .as_nanos();
    let counter = INVALIDATION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let caller_reference = format!("list-of-lists-{distribution_id}-{nanos}-{counter}");

    let paths = Paths::builder()
        .quantity(1)
        .items("/index.html")
        .build()
        .context("build invalidation Paths")?;

    let batch = InvalidationBatch::builder()
        .paths(paths)
        .caller_reference(caller_reference)
        .build()
        .context("build InvalidationBatch")?;

    info!("Invalidating /index.html on distribution {distribution_id} for sites {sites:?}");
    client
        .create_invalidation()
        .distribution_id(distribution_id)
        .invalidation_batch(batch)
        .send()
        .await
        .with_context(|| format!("create_invalidation for distribution {distribution_id}"))?;

    Ok(())
}

// Cached per warm container: alias -> distribution id. Populated on first
// lookup and refreshed on miss so newly created distributions are picked up
// without a redeploy.
static DISTRIBUTION_CACHE: LazyLock<Mutex<Option<HashMap<String, String>>>> =
    LazyLock::new(|| Mutex::new(None));

async fn distribution_id_for_alias(
    client: &CloudFrontClient,
    alias: &str,
) -> Result<Option<String>> {
    // Hold the lock across the API call so concurrent callers on a cold cache
    // don't each fire their own list_distributions request.
    let mut cache = DISTRIBUTION_CACHE.lock().await;
    if let Some(map) = cache.as_ref()
        && let Some(id) = map.get(alias)
    {
        debug!("Distribution cache hit for {alias}");
        return Ok(Some(id.clone()));
    }

    debug!("Distribution cache miss for {alias}; refreshing");
    let fresh = list_distribution_aliases(client).await?;
    let result = fresh.get(alias).cloned();
    *cache = Some(fresh);
    Ok(result)
}

async fn list_distribution_aliases(client: &CloudFrontClient) -> Result<HashMap<String, String>> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut marker: Option<String> = None;
    loop {
        let mut req = client.list_distributions();
        if let Some(m) = marker {
            req = req.marker(m);
        }
        let response = req.send().await.context("list_distributions")?;
        let Some(list) = response.distribution_list else {
            break;
        };
        for item in list.items() {
            if let Some(aliases) = item.aliases.as_ref() {
                for alias in aliases.items() {
                    if let Some(existing) = out.insert(alias.clone(), item.id.clone())
                        && existing != item.id
                    {
                        warn!(
                            "CloudFront alias {alias} appears on multiple distributions ({existing} and {new}); using {new}",
                            new = item.id,
                        );
                    }
                }
            }
        }
        if list.is_truncated {
            marker = list.next_marker;
            if marker.is_none() {
                break;
            }
        } else {
            break;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_no_failures_is_success() {
        assert!(fail_if_any(&[]).is_ok());
    }

    #[test]
    fn test_any_failure_fails_the_invocation_and_names_it() {
        let failures = vec![
            "render of a.example.com".to_string(),
            "invalidation of distribution E123".to_string(),
        ];

        let message = fail_if_any(&failures).unwrap_err().to_string();

        assert!(message.contains("render of a.example.com"), "{message}");
        assert!(message.contains("distribution E123"), "{message}");
    }
}
