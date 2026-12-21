use anyhow::{Context, Result};
use kube::{
    Client, Config,
    config::{KubeConfigOptions, Kubeconfig},
};
use std::time::Duration;

pub struct Connection {
    pub client: Client,
    pub version: String,
}

/// Connects to a context and checks that the API server answers.
pub async fn connect(kubeconfig: Kubeconfig, context: String) -> Result<Connection> {
    let options = KubeConfigOptions { context: Some(context), ..Default::default() };
    let config = Config::from_custom_kubeconfig(kubeconfig, &options).await?;
    let client = Client::try_from(config)?;
    let info = tokio::time::timeout(Duration::from_secs(20), client.apiserver_version())
        .await
        .context("the API server did not answer within 20s")??;
    Ok(Connection { client, version: info.git_version })
}

/// Waits until the API server stops answering (or answers again) and returns the new state.
///
/// A dropped VPN or a closed laptop leaves watches silently hanging, and the
/// library only gives up on them after about five minutes.
pub async fn health_change(client: &Client, healthy: bool) -> bool {
    loop {
        tokio::time::sleep(Duration::from_secs(if healthy { 10 } else { 3 })).await;
        let answer = tokio::time::timeout(Duration::from_secs(5), client.apiserver_version()).await;
        // Any HTTP answer, even an error, means the connection works.
        let now = matches!(answer, Ok(Ok(_) | Err(kube::Error::Api(_))));
        if now != healthy {
            return now;
        }
    }
}

/// One readable line from an error chain.
pub fn explain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut cur = Some(err);
    let mut last = err.to_string();
    while let Some(e) = cur {
        if let Some(kube::Error::Api(s)) = e.downcast_ref::<kube::Error>() {
            return match s.code {
                403 => format!("access denied: {}", s.message),
                _ => s.message.clone(),
            };
        }
        last = e.to_string();
        cur = e.source();
    }
    last
}
