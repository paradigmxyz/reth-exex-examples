use clap::Parser;

use exex::ExEx;
use network::{cli_ext::Discv5ArgsExt, DiscV5ExEx};
use reth::chainspec::EthereumChainSpecParser;
use reth_node_ethereum::EthereumNode;

mod exex;
mod network;

fn main() -> eyre::Result<()> {
    reth::cli::Cli::<EthereumChainSpecParser, Discv5ArgsExt>::parse().run(
        |builder, args| async move {
            let handle = builder
                .node(EthereumNode::default())
                .install_exex("exex-discv5", move |ctx| async move {
                    // start Discv5 task
                    let disc_v5 = DiscV5ExEx::new(args).await?;

                    // start exex task with discv5
                    Ok(ExEx::new(ctx, disc_v5))
                })
                .launch_with_debug_capabilities()
                .await?;

            handle.wait_for_node_exit().await
        },
    )
}
