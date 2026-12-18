use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

use akd_watch_common::storage::{
    namespaces::{NamespaceRepository, NamespaceStorage},
    signatures::SignatureStorage,
    signing_keys::SigningKeyStorage,
};
use anyhow::{Context, Result};
use futures_util::future::{self, JoinAll};
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::config::AuditorConfig;
use crate::namespace_auditor::NamespaceAuditor;

/// Main auditor application
pub struct AuditorApp {
    namespace_repository: Arc<RwLock<NamespaceStorage>>,
    signing_key_repository: Arc<RwLock<SigningKeyStorage>>,
    signature_storage_map: HashMap<String, SignatureStorage>,
    sleep_duration: Duration,
    shutdown_tx: broadcast::Sender<()>,
    complete_handle: Option<JoinAll<tokio::task::JoinHandle<()>>>,
}

impl AuditorApp {
    /// Build the auditor application from configuration
    pub async fn from_config(config: AuditorConfig) -> Result<Self> {
        info!(
            "Initializing auditor with {} namespaces",
            config.namespaces.len()
        );

        // Initialize repositories and storage based on config
        let namespace_repository = {
            let mut namespace_repository = config
                .namespace_storage
                .build_namespace_storage(&config.data_directory());
            Self::populate_namespace_repository(&mut namespace_repository, &config)
                .await
                .with_context(|| "Failed to populate namespace repository")?;
            namespace_repository
        };
        let signature_storage_map = config
            .signature_storage
            .build_signature_storage(&namespace_repository, &config.data_directory())
            .await?;
        let signing_key_repository = Arc::new(RwLock::new(
            config
                .signing
                .build_signing_key_storage(&config.data_directory()),
        ));

        // Create shutdown channel
        let (shutdown_tx, _) = broadcast::channel(1);

        Ok(AuditorApp {
            namespace_repository: Arc::new(RwLock::new(namespace_repository)),
            signing_key_repository,
            signature_storage_map,
            sleep_duration: config.sleep_duration(),
            shutdown_tx,
            complete_handle: None,
        })
    }

    /// Run the auditor application
    pub async fn run(&mut self) -> Result<()> {
        // Get all namespaces from the repository
        let namespace_infos = self
            .namespace_repository
            .read()
            .await
            .list_namespaces()
            .await
            .with_context(|| "Failed to get namespaces from repository")?;

        let mut handles = Vec::new();

        for namespace_info in namespace_infos {
            let signature_storage = self
                .signature_storage_map
                .get(&namespace_info.name)
                .with_context(|| {
                    format!(
                        "Missing signature storage for namespace {}",
                        namespace_info.name
                    )
                })?
                .clone();

            let auditor = NamespaceAuditor::new(
                namespace_info.clone(),
                self.namespace_repository.clone(),
                self.signing_key_repository.clone(),
                signature_storage,
                self.sleep_duration,
                self.shutdown_tx.subscribe(),
            );

            let handle = tokio::spawn(async move {
                info!(
                    namespace = ?namespace_info,
                    "Starting auditor for namespace"
                );

                if let Err(e) = auditor.run().await {
                    warn!(
                        namespace = namespace_info.name,
                        error = %e,
                        "Namespace auditor exited with error"
                    );
                }
            });

            handles.push(handle);
        }

        info!("Started {} namespace auditors", handles.len());

        // Wait for all auditors to complete
        self.complete_handle = Some(future::join_all(handles));
        self.wait_for_complete().await;

        info!("All auditors completed");
        Ok(())
    }

    async fn wait_for_complete(&mut self) {
        if let Some(handle) = self.complete_handle.take() {
            info!("Waiting for auditors to complete");
            let results = handle.await;
            for result in results {
                if let Err(e) = result {
                    warn!(error = %e, "Auditor task completed with error during shutdown");
                }
            }
            info!("All auditors completed during shutdown");
        } else {
            info!("No auditors were running during shutdown");
        }
    }

    /// Gracefully shutdown all auditors
    pub async fn shutdown(&mut self) -> Result<()> {
        info!("Initiating graceful shutdown");
        self.shutdown_tx
            .send(())
            .map_err(|_| anyhow::anyhow!("Failed to send shutdown signal - no receivers"))?;

        self.wait_for_complete().await;

        Ok(())
    }

    async fn populate_namespace_repository<T: NamespaceRepository>(
        namespace_repository: &mut T,
        config: &AuditorConfig,
    ) -> Result<()> {
        let existing_namespaces = namespace_repository
            .list_namespaces()
            .await
            .unwrap_or_default();

        for ns_config in &config.namespaces {
            let existing_info = existing_namespaces
                .iter()
                .find(|info| info.name == ns_config.name);

            let (namespace_info, changed) = ns_config
                .to_namespace_info(existing_info)
                .with_context(|| format!("Configuration error for namespace {}", ns_config.name))?;

            match existing_info {
                None => {
                    info!(namespace = ?namespace_info, "Adding new namespace to repository");
                    namespace_repository
                        .add_namespace(namespace_info.clone())
                        .await
                        .with_context(|| format!("Failed to add namespace {}", ns_config.name))?;
                }
                Some(existing) if changed => {
                    info!(
                        namespace = ns_config.name,
                        old_status = ?existing.status,
                        new_status = ?namespace_info.status,
                        "Updating namespace status in repository"
                    );
                    namespace_repository
                        .update_namespace(namespace_info.clone())
                        .await
                        .with_context(|| {
                            format!("Failed to update namespace {}", ns_config.name)
                        })?;
                }
                Some(_) => {
                    info!(
                        namespace = ns_config.name,
                        "Using existing namespace from repository (no changes)"
                    );
                }
            }
        }

        Ok(())
    }
}
