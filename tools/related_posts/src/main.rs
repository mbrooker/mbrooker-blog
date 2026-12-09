use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use aws_sdk_bedrockruntime::primitives::Blob;
use aws_sdk_bedrockruntime::Client as BedrockClient;
use futures::future::join_all;
use ndarray::{Array1, ArrayView1};
use rusqlite::{Connection, Result as SqliteResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;
use yaml_edit::Document;

// Number of related posts to include
const NUM_RELATED_POSTS: usize = 3;
// Number of mid-ranked discovery posts to include
const NUM_DISSIMILAR_POSTS: usize = 1;
// US cross-Region inference profile for Cohere Embed v4
const EMBEDDINGS_MODEL_ID: &str = "us.cohere.embed-v4:0";
const EMBEDDING_DIMENSIONS: usize = 1024;

#[derive(Debug, Clone)]
struct BlogPost {
    path: PathBuf,
    frontmatter: String,
    body: String,
    title: String,
    url: String,
    embedding: Option<Vec<f32>>,
    content_hash: String,
}

#[derive(Serialize)]
struct CohereEmbeddingRequest<'a> {
    input_type: &'static str,
    texts: [&'a str; 1],
    embedding_types: [&'static str; 1],
    output_dimension: usize,
    truncate: &'static str,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CohereEmbeddings {
    Float(Vec<Vec<f32>>),
    ByType { float: Vec<Vec<f32>> },
}

#[derive(Deserialize)]
struct CohereEmbeddingResponse {
    embeddings: CohereEmbeddings,
}

fn split_frontmatter(content: &str) -> Result<(&str, &str), Box<dyn Error>> {
    let opening_end = content
        .find('\n')
        .map(|index| index + 1)
        .ok_or("post is missing a YAML frontmatter opening line")?;

    if content[..opening_end].trim_end_matches(['\r', '\n']) != "---" {
        return Err("post does not start with a YAML frontmatter delimiter".into());
    }

    let mut line_start = opening_end;
    for line in content[opening_end..].split_inclusive('\n') {
        let line_end = line_start + line.len();
        if line.trim_end_matches(['\r', '\n']) == "---" {
            return Ok((&content[opening_end..line_start], &content[line_end..]));
        }
        line_start = line_end;
    }

    Err("post is missing a YAML frontmatter closing delimiter".into())
}

fn extract_title(frontmatter: &str) -> Result<String, Box<dyn Error>> {
    let document = Document::from_str(frontmatter)?;
    let mapping = document
        .as_mapping()
        .ok_or("YAML frontmatter must be a mapping")?;
    let title_value = mapping
        .get("title")
        .ok_or("YAML frontmatter must contain a title")?;
    let title = title_value
        .as_scalar()
        .ok_or("YAML frontmatter title must be a scalar")?;

    Ok(title.as_string())
}

fn extract_url(path: &Path) -> String {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("post filename must be valid UTF-8");

    // Extract date and slug from filename (YYYY-MM-DD-slug.md)
    let parts: Vec<&str> = file_name.split('-').collect();
    if parts.len() >= 4 {
        let year = parts[0];
        let month = parts[1];
        let day = parts[2];
        let slug_with_ext: String = parts[3..].join("-");
        let slug = slug_with_ext.trim_end_matches(".md");

        return format!("/{year}/{month}/{day}/{slug}.html");
    }

    format!("/{file_name}")
}

fn make_embedding_request(text: &str) -> CohereEmbeddingRequest<'_> {
    CohereEmbeddingRequest {
        input_type: "clustering",
        texts: [text],
        embedding_types: ["float"],
        output_dimension: EMBEDDING_DIMENSIONS,
        // Fail rather than silently discard part of a post. Cohere Embed v4 accepts
        // up to roughly 128K tokens, which is larger than the blog posts.
        truncate: "NONE",
    }
}

async fn get_embedding(client: &BedrockClient, text: &str) -> Result<Vec<f32>, Box<dyn Error>> {
    let request = make_embedding_request(text);

    let request_json = match serde_json::to_string(&request) {
        Ok(json) => json,
        Err(e) => {
            eprintln!("Error serializing embedding request to JSON: {e}");
            eprintln!("Request text length: {} bytes", text.len());
            return Err(Box::new(e));
        }
    };

    eprintln!("Making embedding request to model: {EMBEDDINGS_MODEL_ID}");
    eprintln!("Request payload size: {} bytes", request_json.len());

    let response = match client
        .invoke_model()
        .model_id(EMBEDDINGS_MODEL_ID)
        .content_type("application/json")
        .accept("application/json")
        .body(Blob::new(request_json))
        .send()
        .await
    {
        Ok(resp) => resp,
        Err(e) => {
            eprintln!("Error invoking Bedrock model:");
            eprintln!("  Model ID: {EMBEDDINGS_MODEL_ID}");
            eprintln!("  Error: {e}");

            if let Some(service_err) = e.as_service_error() {
                eprintln!("  Service error details: {service_err:?}");
            }

            return Err(Box::new(e));
        }
    };

    let response_body = response.body.as_ref();
    let response_json: CohereEmbeddingResponse =
        serde_json::from_slice(response_body).map_err(|e| {
            eprintln!("Error parsing Cohere embedding response: {e}");
            e
        })?;

    let mut embeddings = match response_json.embeddings {
        CohereEmbeddings::Float(embeddings) => embeddings,
        CohereEmbeddings::ByType { float } => float,
    };

    let embedding = embeddings.pop().ok_or("Cohere returned no embeddings")?;
    if embedding.len() != EMBEDDING_DIMENSIONS {
        return Err(format!(
            "Cohere returned {} dimensions; expected {EMBEDDING_DIMENSIONS}",
            embedding.len()
        )
        .into());
    }

    Ok(embedding)
}

fn cosine_similarity(v1: &[f32], v2: &[f32]) -> f32 {
    let v1_array = Array1::from_vec(v1.to_vec());
    let v2_array = Array1::from_vec(v2.to_vec());

    let v1_view = v1_array.view();
    let v2_view = v2_array.view();

    let dot_product = dot(&v1_view, &v2_view);
    let norm1 = norm(&v1_view);
    let norm2 = norm(&v2_view);

    if norm1 == 0.0 || norm2 == 0.0 {
        return 0.0;
    }

    dot_product / (norm1 * norm2)
}

fn dot(v1: &ArrayView1<f32>, v2: &ArrayView1<f32>) -> f32 {
    v1.dot(v2)
}

fn norm(v: &ArrayView1<f32>) -> f32 {
    v.dot(v).sqrt()
}

fn set_url_sequence(
    mapping: &yaml_edit::Mapping,
    key: &str,
    posts: &[&BlogPost],
) -> Result<(), Box<dyn Error>> {
    if posts.is_empty() {
        mapping.remove(key);
        return Ok(());
    }

    // JSON string syntax is valid YAML and gives us correct escaping.
    let sequence_yaml = posts
        .iter()
        .map(|post| serde_json::to_string(&post.url).map(|url| format!("- {url}")))
        .collect::<Result<Vec<_>, _>>()?
        .join("\n");
    let sequence_document = Document::from_str(&sequence_yaml)?;
    let sequence = sequence_document
        .as_sequence()
        .ok_or("generated related-posts value must be a YAML sequence")?;
    mapping.set(key, sequence);

    Ok(())
}

fn update_frontmatter(
    post: &BlogPost,
    related_posts: &[&BlogPost],
    dissimilar_posts: &[&BlogPost],
) -> Result<String, Box<dyn Error>> {
    let document = Document::from_str(&post.frontmatter)?;
    let mapping = document
        .as_mapping()
        .ok_or("YAML frontmatter must be a mapping")?;

    set_url_sequence(&mapping, "related_posts", related_posts)?;
    set_url_sequence(&mapping, "dissimilar_posts", dissimilar_posts)?;

    Ok(document.to_string())
}

fn calculate_content_hash(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    hex::encode(hasher.finalize())
}

fn init_embeddings_db(db_path: &Path) -> SqliteResult<Connection> {
    let conn = Connection::open(db_path)?;

    conn.execute(
        "CREATE TABLE IF NOT EXISTS embeddings (
            content_hash TEXT PRIMARY KEY,
            embedding BLOB NOT NULL,
            model_id TEXT NOT NULL,
            created_at DATETIME DEFAULT CURRENT_TIMESTAMP
        )",
        [],
    )?;

    Ok(conn)
}

fn clear_embeddings_cache(conn: &Connection) -> SqliteResult<usize> {
    conn.execute("DELETE FROM embeddings", [])
}

fn get_cached_embedding(
    conn: &Connection,
    content_hash: &str,
    model_id: &str,
) -> SqliteResult<Option<Vec<f32>>> {
    let mut stmt =
        conn.prepare("SELECT embedding FROM embeddings WHERE content_hash = ?1 AND model_id = ?2")?;

    let mut rows = stmt.query_map([content_hash, model_id], |row| {
        let blob: Vec<u8> = row.get(0)?;
        // Deserialize the blob back to Vec<f32>
        let embedding: Vec<f32> = bincode::deserialize(&blob).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(e))
        })?;
        Ok(embedding)
    })?;

    if let Some(row) = rows.next() {
        Ok(Some(row?))
    } else {
        Ok(None)
    }
}

fn cache_embedding(
    conn: &Connection,
    content_hash: &str,
    embedding: &[f32],
    model_id: &str,
) -> SqliteResult<()> {
    // Serialize the embedding to bytes
    let embedding_blob = bincode::serialize(embedding)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;

    conn.execute(
        "INSERT OR REPLACE INTO embeddings (content_hash, embedding, model_id) VALUES (?1, ?2, ?3)",
        rusqlite::params![content_hash, embedding_blob, model_id],
    )?;

    Ok(())
}

fn find_blog_root() -> PathBuf {
    // First, try to use the current directory
    let current_dir = env::current_dir().expect("Failed to get current directory");

    // Check if we're in the blog root (has _posts directory)
    if current_dir.join("_posts").exists() {
        return current_dir;
    }

    // Check if we're in the tools/related_posts directory
    let parent_dir = current_dir
        .parent()
        .expect("Failed to get parent directory");
    if parent_dir.file_name().is_some_and(|name| name == "tools") {
        let blog_root = parent_dir
            .parent()
            .expect("Failed to get blog root directory");
        if blog_root.join("_posts").exists() {
            return blog_root.to_path_buf();
        }
    }

    // If we're already in the tools directory
    if current_dir.file_name().is_some_and(|name| name == "tools") {
        let blog_root = current_dir
            .parent()
            .expect("Failed to get blog root directory");
        if blog_root.join("_posts").exists() {
            return blog_root.to_path_buf();
        }
    }

    // If we're in the related_posts directory
    if current_dir
        .file_name()
        .is_some_and(|name| name == "related_posts")
    {
        let tools_dir = current_dir.parent().expect("Failed to get tools directory");
        if tools_dir.file_name().is_some_and(|name| name == "tools") {
            let blog_root = tools_dir
                .parent()
                .expect("Failed to get blog root directory");
            if blog_root.join("_posts").exists() {
                return blog_root.to_path_buf();
            }
        }
    }

    panic!("Could not find blog root directory with _posts folder");
}

fn centered_window_start(total: usize, count: usize) -> usize {
    total.saturating_sub(count) / 2
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    println!("Starting related posts generator...");

    let args: Vec<String> = env::args().collect();
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let drop_cache = args.iter().any(|arg| arg == "--drop-cache");

    if dry_run {
        println!("Running in dry-run mode (post files will not be modified)");
    }

    // Find the blog root directory
    let blog_root = find_blog_root();
    println!("Found blog root at: {}", blog_root.display());

    // Set the posts directory relative to the blog root
    let posts_dir = blog_root.join("_posts");
    println!("Reading blog posts from: {}", posts_dir.display());

    let mut posts = Vec::new();

    // Read all markdown files in the _posts directory
    for entry in WalkDir::new(&posts_dir).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "md") {
            let mut file = File::open(path)?;
            let mut content = String::new();
            file.read_to_string(&mut content)?;

            let (frontmatter, body) = split_frontmatter(&content)
                .map_err(|e| format!("Failed to parse frontmatter in {}: {e}", path.display()))?;
            let title = extract_title(frontmatter)
                .map_err(|e| format!("Failed to read title in {}: {e}", path.display()))?;
            let url = extract_url(path);

            // Calculate content hash for memoization.
            let text_for_embedding = format!("{title}\n\n{body}");
            let content_hash = calculate_content_hash(&text_for_embedding);

            posts.push(BlogPost {
                path: path.to_path_buf(),
                frontmatter: frontmatter.to_string(),
                body: body.to_string(),
                title,
                url,
                embedding: None,
                content_hash,
            });
        }
    }

    println!("Found {} posts", posts.len());

    // Initialize SQLite database for embedding memoization
    let db_path = blog_root.join("embeddings_cache.db");
    println!("Initializing embeddings cache at: {}", db_path.display());
    let conn = init_embeddings_db(&db_path)?;
    if drop_cache {
        let deleted = clear_embeddings_cache(&conn)?;
        println!("Dropped {deleted} cached embeddings");
    }

    // Initialize AWS SDK
    println!("Initializing AWS SDK...");
    let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let bedrock_client = BedrockClient::new(&config);

    // Generate embeddings for all posts (using cache when available)
    println!("Generating embeddings using Cohere Embed v4 (with caching)...");

    let mut posts_with_embeddings = Vec::new();
    let mut cache_hits = 0;
    let mut cache_misses = 0;

    // Process posts in batches to avoid overwhelming the API
    let batch_size = 10;
    let mut posts_needing_embeddings = Vec::new();

    // First pass: check cache for all posts
    for post in &posts {
        let mut post_clone = post.clone();

        // Try to get cached embedding
        match get_cached_embedding(&conn, &post.content_hash, EMBEDDINGS_MODEL_ID) {
            Ok(Some(cached_embedding)) => {
                post_clone.embedding = Some(cached_embedding);
                posts_with_embeddings.push(post_clone);
                cache_hits += 1;
                println!("Using cached embedding for: {}", post.path.display());
            }
            Ok(None) => {
                posts_needing_embeddings.push(post_clone);
                cache_misses += 1;
            }
            Err(e) => {
                eprintln!("Error checking cache for {}: {}", post.path.display(), e);
                posts_needing_embeddings.push(post_clone);
                cache_misses += 1;
            }
        }
    }

    println!("Cache stats: {cache_hits} hits, {cache_misses} misses");

    // Second pass: generate embeddings for posts not in cache
    if !posts_needing_embeddings.is_empty() {
        println!(
            "Generating {} new embeddings...",
            posts_needing_embeddings.len()
        );

        for chunk in posts_needing_embeddings.chunks(batch_size) {
            let mut futures = Vec::new();

            for post in chunk {
                let text_for_embedding = format!("{}\n\n{}", post.title, post.body);
                let client = &bedrock_client;

                let future = async move {
                    let mut post_clone = post.clone();
                    match get_embedding(client, &text_for_embedding).await {
                        Ok(embedding) => {
                            post_clone.embedding = Some(embedding);
                            println!("Generated embedding for: {}", post_clone.path.display());
                            Ok(post_clone)
                        }
                        Err(e) => {
                            eprintln!(
                                "Error generating embedding for {}: {}",
                                post_clone.path.display(),
                                e
                            );
                            Err(e)
                        }
                    }
                };

                futures.push(future);
            }

            let results = join_all(futures).await;

            for result in results {
                match result {
                    Ok(post) => {
                        // Cache the new embedding
                        if let Some(ref embedding) = post.embedding {
                            if let Err(e) = cache_embedding(
                                &conn,
                                &post.content_hash,
                                embedding,
                                EMBEDDINGS_MODEL_ID,
                            ) {
                                eprintln!(
                                    "Warning: Failed to cache embedding for {}: {}",
                                    post.path.display(),
                                    e
                                );
                            }
                        }
                        posts_with_embeddings.push(post);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }

    // Calculate similarities and find related posts using embeddings
    println!("Finding related posts using embedding-based similarity (cosine similarity)...");
    let mut related_posts_map: HashMap<PathBuf, Vec<&BlogPost>> = HashMap::new();
    let mut dissimilar_posts_map: HashMap<PathBuf, Vec<&BlogPost>> = HashMap::new();

    for i in 0..posts_with_embeddings.len() {
        let mut similarities: Vec<(usize, f32)> = Vec::new();

        if let Some(ref embedding_i) = posts_with_embeddings[i].embedding {
            for (j, post_j) in posts_with_embeddings.iter().enumerate() {
                if i != j {
                    if let Some(ref embedding_j) = post_j.embedding {
                        let similarity = cosine_similarity(embedding_i, embedding_j);
                        similarities.push((j, similarity));
                    }
                }
            }

            // Sort by similarity (highest first)
            similarities.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

            // Take top N related posts (most similar)
            let related: Vec<&BlogPost> = similarities
                .iter()
                .take(NUM_RELATED_POSTS)
                .map(|(idx, _)| &posts_with_embeddings[*idx])
                .collect();

            // Keep the discovery pick near the median instead of choosing a corpus outlier.
            let mid_start = centered_window_start(similarities.len(), NUM_DISSIMILAR_POSTS);
            let dissimilar: Vec<&BlogPost> = similarities
                .iter()
                .skip(mid_start)
                .take(NUM_DISSIMILAR_POSTS)
                .map(|(idx, _)| &posts_with_embeddings[*idx])
                .collect();

            related_posts_map.insert(posts_with_embeddings[i].path.clone(), related);
            dissimilar_posts_map.insert(posts_with_embeddings[i].path.clone(), dissimilar);
        }
    }

    // Update frontmatter in each post
    println!("Updating post frontmatter...");
    for post in &posts_with_embeddings {
        let related = related_posts_map
            .get(&post.path)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let dissimilar = dissimilar_posts_map
            .get(&post.path)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let updated_frontmatter = update_frontmatter(post, related, dissimilar).map_err(|e| {
            format!(
                "Failed to update frontmatter in {}: {e}",
                post.path.display()
            )
        })?;
        let frontmatter_newline = if updated_frontmatter.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let updated_content = format!(
            "---\n{updated_frontmatter}{frontmatter_newline}---\n{}",
            post.body
        );

        // Write updated content back to file (unless in dry-run mode)
        if !dry_run {
            let mut file = File::create(&post.path)?;
            file.write_all(updated_content.as_bytes())?;
        }

        println!("Updated: {}", post.path.display());
    }

    if dry_run {
        println!("Dry run completed. No post files were modified.");
    } else {
        println!(
            "Done! Updated {} posts with related posts information.",
            posts_with_embeddings.len()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_post(url: &str) -> BlogPost {
        BlogPost {
            path: PathBuf::from("test.md"),
            frontmatter: "layout: post\ntitle: Test\n".to_string(),
            body: String::new(),
            title: "Test".to_string(),
            url: url.to_string(),
            embedding: None,
            content_hash: String::new(),
        }
    }

    #[test]
    fn parses_frontmatter_delimiters_and_yaml_title() {
        let content = "---\nlayout: post\ntitle: \"Correct Software II: What Went Wrong\"\n---\nbody with --- inline\n";
        let (frontmatter, body) = split_frontmatter(content).unwrap();

        assert_eq!(
            extract_title(frontmatter).unwrap(),
            "Correct Software II: What Went Wrong"
        );
        assert_eq!(body, "body with --- inline\n");
    }

    #[test]
    fn frontmatter_updates_are_lossless_and_idempotent() {
        let mut post = test_post("/source.html");
        post.frontmatter = concat!(
            "layout: post\n",
            "# Keep this comment.\n",
            "title: \"Source\"\n",
            "related_posts:\n",
            "  - \"/old-related.html\"\n",
            "dissimilar_posts:\n",
            "  - \"/old-dissimilar.html\"\n",
            "custom_field: keep-me\n"
        )
        .to_string();
        let related = test_post("/new-related.html");
        let discovery = test_post("/new-discovery.html");

        let updated = update_frontmatter(&post, &[&related], &[&discovery]).unwrap();
        assert!(updated.contains("# Keep this comment."));
        assert!(updated.contains("custom_field: keep-me"));
        assert!(updated.contains("/new-related.html"));
        assert!(updated.contains("/new-discovery.html"));
        assert!(!updated.contains("/old-related.html"));
        assert!(!updated.contains("/old-dissimilar.html"));

        post.frontmatter = updated.clone();
        assert_eq!(
            update_frontmatter(&post, &[&related], &[&discovery]).unwrap(),
            updated
        );
    }

    #[test]
    fn embedding_request_keeps_text_beyond_eight_thousand_bytes() {
        let text = "é".repeat(5_000);
        let request = make_embedding_request(&text);

        assert_eq!(request.texts[0], text);
        assert_eq!(request.truncate, "NONE");
    }

    #[test]
    fn cohere_response_accepts_single_and_named_float_embeddings() {
        let direct: CohereEmbeddingResponse =
            serde_json::from_str(r#"{"embeddings":[[1.0,2.0]]}"#).unwrap();
        let named: CohereEmbeddingResponse =
            serde_json::from_str(r#"{"embeddings":{"float":[[1.0,2.0]]}}"#).unwrap();

        assert!(matches!(direct.embeddings, CohereEmbeddings::Float(_)));
        assert!(matches!(named.embeddings, CohereEmbeddings::ByType { .. }));
    }

    #[test]
    fn discovery_window_is_centered() {
        assert_eq!(centered_window_start(9, 1), 4);
        assert_eq!(centered_window_start(10, 2), 4);
        assert_eq!(centered_window_start(1, 3), 0);
    }
}
