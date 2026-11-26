//! orvyn-agent: one agent's service.
//!
//!   orvyn-agent              Orvyn-hosted (a Render web service per agent, AGENT_ID=<id>)
//!   orvyn-agent self-host    your own server: keys from the environment, embedded database

mod hosted;
mod self_host;
mod shared;

fn main() -> anyhow::Result<()> {
    let self_hosted = std::env::args().nth(1).as_deref() == Some("self-host");
    if !self_hosted {
        // On Render the env comes from the service and the linked env group.
        orvyn_core::service::load_dotenv(&["../../.env", ".env"]);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    if self_hosted { rt.block_on(self_host::run()) } else { rt.block_on(hosted::run()) }
}
