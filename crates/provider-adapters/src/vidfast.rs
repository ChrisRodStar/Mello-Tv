//! VidFast discovery via the native v3 protection protocol.

use crate::{
    AdapterError, ProviderHost,
    v3flow::{self, Site},
};
use stream_core::{
    domain::MediaType,
    providers::{AdapterResult, Lookup},
};

const SITE: Site = Site {
    origin: "https://vidfast.vc",
    provider: "vidfast",
    namespace: "vidfast",
};

fn embed_path(title: &stream_core::providers::ProviderTitle) -> Result<String, AdapterError> {
    title.validate().map_err(|_| AdapterError::Input)?;
    Ok(match title.media_type {
        MediaType::Movie => format!("/movie/{}", title.tmdb_id.get()),
        MediaType::Tv => format!(
            "/tv/{}/{}/{}",
            title.tmdb_id.get(),
            title.season.ok_or(AdapterError::Input)?,
            title.episode.ok_or(AdapterError::Input)?
        ),
    })
}

pub fn resolve(lookup: &Lookup, host: &dyn ProviderHost) -> Result<AdapterResult, AdapterError> {
    let path = embed_path(&lookup.title)?;
    v3flow::resolve(&SITE, lookup, &path, host)
}
