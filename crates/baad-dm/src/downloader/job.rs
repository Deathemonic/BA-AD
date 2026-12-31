use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fastcat::fconcat;
use reqwest_middleware::reqwest::Url;
use tokio::fs;
use tokio::time::sleep;
use tracing::debug;

use crate::download::{Download, FetchOutcome};
use crate::downloader::config::DownloaderConfig;
use crate::downloader::pipeline;
use crate::error::Error;
use crate::execution::{Cancellation, ProgressTracker, SharedExecution};
use crate::output::{self, OutputJob};
use crate::transfer::TransferContext;
use crate::zip::{LOCAL_HEADER_MIN_SIZE, ZipFileInfo, ZipLimits, ZipSource};

const RETRY_BASE_DELAY_MS: u64 = 250;

pub struct DownloadJob<'job, 'config> {
    pub shared: &'job SharedExecution,
    pub config: &'job DownloaderConfig<'config>,
    pub download: &'job Download,
    pub zip_limits: ZipLimits,
    pub destination: PathBuf,
    pub cancellation: Arc<Cancellation>
}

impl DownloadJob<'_, '_> {
    pub async fn run(&self, filename: Arc<str>, total: u64) -> Result<FetchOutcome, Error> {
        let output_lock = output::lock_file(
            &self.destination.with_added_extension("baad-lock"),
            &self.cancellation
        )
        .await?;

        let mut job = OutputJob::new(
            self.download,
            self.destination.clone(),
            Arc::clone(&self.cancellation),
            output_lock
        );

        if self.download.is_extraction() {
            if let Some(entry) = self.download.zip_entry {
                job.expected_size.get_or_insert(entry.size);
                job.expected_hash.get_or_insert_with(|| entry.crc.to_string());
            } else {
                self.indexed_member(&mut job).await?;
            }
        }

        if !self.config.overwrite
            && output::verify_file(
                &self.shared.blocking,
                &self.destination,
                job.expected_size,
                job.expected_hash.as_ref()
            )
            .await?
        {
            let size = fs::metadata(&self.destination).await?.len();

            return Ok(FetchOutcome::skipped("File exists with matching metadata", size));
        }

        output::create_parent_dir(&self.destination).await?;

        if self.download.is_extraction() {
            return self.extract_zip(job).await;
        }

        let progress = Arc::new(ProgressTracker::new(
            filename,
            total,
            self.download.progress_limits(),
            Arc::clone(&self.config.observer)
        ));
        let transfer = TransferContext {
            shared: self.shared,
            config: self.config,
            progress,
            cancellation: Arc::clone(&self.cancellation)
        };

        pipeline::fetch_source(&self.download.source, &transfer, job).await
    }

    async fn indexed_member(
        &self,
        job: &mut OutputJob
    ) -> Result<(ZipSource<'_>, ZipFileInfo), Error> {
        let target = self.download.target_file.as_ref().ok_or(Error::MissingZipTarget)?;
        let url = self.download.url().ok_or(Error::MissingZipUrl)?;
        let mut source = self.zip_source(url);
        let index = self.shared.zip_cache.get_index(source).await?;
        let info = index.get(target).ok_or_else(|| {
            Error::Archive(fconcat!("File '", target, "' not found in ZIP").into())
        })?;

        source.total_size = Some(index.total_size);
        job.expected_size = Some(self.download.size.unwrap_or(info.uncompressed_size));

        if self.download.hash.is_none() {
            job.expected_hash = index.crc(target).map(|crc| crc.to_string());
        }

        Ok((source, *info))
    }

    async fn extract_zip(&self, mut job: OutputJob) -> Result<FetchOutcome, Error> {
        let data = self.fetch_zip_member(&mut job).await?;
        let size = job.finish_bytes(self.shared, data).await?;

        Ok(FetchOutcome::success(size, false))
    }

    async fn fetch_zip_member(&self, job: &mut OutputJob) -> Result<Bytes, Error> {
        if let Some(entry) = self.download.zip_entry {
            self.cancellation.check()?;

            let target = self.download.target_file.as_ref().ok_or(Error::MissingZipTarget)?;
            let url = self.download.url().ok_or(Error::MissingZipUrl)?;
            let source = self.zip_source(url);
            let total =
                entry.compressed_size.saturating_add((LOCAL_HEADER_MIN_SIZE + target.len()) as u64);
            let progress = self.zip_progress(total);

            match source.extract_catalog_member(entry, target, &progress).await {
                Ok(data) => return Ok(data),
                Err(error) => debug!(%target, %error, "Falling back to ZIP index")
            }
        }

        let mut last_error = None;

        for attempt in 0..=self.config.retries {
            self.cancellation.check()?;

            match self.try_indexed_member(job).await {
                Ok(data) => return Ok(data),
                Err(error) => last_error = Some(error)
            }

            if attempt < self.config.retries {
                let shift = attempt.min(8);

                sleep(Duration::from_millis(RETRY_BASE_DELAY_MS << shift)).await;
            }
        }

        Err(last_error.unwrap_or(Error::TransferNotStarted))
    }

    async fn try_indexed_member(&self, job: &mut OutputJob) -> Result<Bytes, Error> {
        let (source, info) = self.indexed_member(job).await?;
        let progress = self.zip_progress(info.compressed_size);

        source.extract_member(&info, Some(&progress)).await
    }

    fn zip_source<'a>(&'a self, url: &'a Url) -> ZipSource<'a> {
        let mut source = ZipSource::new(&self.shared.client, url, Some(&self.shared.requests))
            .with_blocking_limiter(&self.shared.blocking);
        source.limits = self.zip_limits;

        source
    }

    fn zip_progress(&self, total: u64) -> ProgressTracker {
        let progress = ProgressTracker::new(
            self.download.filename.as_str().into(),
            total,
            vec![Some(total)],
            Arc::clone(&self.config.observer)
        );
        progress.complete_position(0, 0);

        progress
    }
}
