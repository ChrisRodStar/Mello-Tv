//! VidCore discovery via the native v3 protection protocol.

use crate::{
    AdapterError, ProviderHost,
    v3flow::{self, Site},
};
use stream_core::{
    domain::MediaType,
    providers::{AdapterResult, Lookup, ProviderTitle},
};

const SITE: Site = Site {
    origin: "https://vidcore.io",
    provider: "vidcore",
    namespace: "vidcore",
};

fn is_valid_imdb(imdb: &str) -> bool {
    imdb.len() >= 4
        && imdb.len() <= 16
        && imdb.starts_with("tt")
        && imdb[2..].bytes().all(|b| b.is_ascii_digit())
}

fn embed_path(title: &ProviderTitle, use_imdb: bool) -> Result<String, AdapterError> {
    title.validate().map_err(|_| AdapterError::Input)?;
    let id = if use_imdb {
        if !is_valid_imdb(&title.imdb_id) {
            return Err(AdapterError::Input);
        }
        title.imdb_id.clone()
    } else {
        title.tmdb_id.get().to_string()
    };
    Ok(match title.media_type {
        MediaType::Movie => format!("/movie/{id}"),
        MediaType::Tv => format!(
            "/tv/{id}/{}/{}",
            title.season.ok_or(AdapterError::Input)?,
            title.episode.ok_or(AdapterError::Input)?
        ),
    })
}

pub fn resolve(lookup: &Lookup, host: &dyn ProviderHost) -> Result<AdapterResult, AdapterError> {
    match v3flow::resolve(&SITE, lookup, &embed_path(&lookup.title, false)?, host) {
        Ok(result) => Ok(result),
        Err(AdapterError::Unavailable(_)) if is_valid_imdb(&lookup.title.imdb_id) => {
            v3flow::resolve(&SITE, lookup, &embed_path(&lookup.title, true)?, host)
        }
        Err(err) => Err(err),
    }
}
