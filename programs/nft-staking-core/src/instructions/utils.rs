use anchor_lang::prelude::*;
use mpl_core::{
    accounts::BaseCollectionV1,
    fetch_plugin,
    instructions::{AddCollectionPluginV1CpiBuilder, UpdateCollectionPluginV1CpiBuilder},
    types::{Attribute, Attributes, Plugin, PluginAuthority, PluginType},
};

use crate::errors::StakingError;

/// Attribute key on the Collection account that tracks how many NFTs are staked.
pub const TOTAL_STAKED_KEY: &str = "total_staked";

/// Increments or decrements the `total_staked` attribute on the Collection's
/// Attributes plugin, signing with the update authority PDA.
///
/// If the collection has no Attributes plugin yet (collections created before this
/// feature), it is added on the fly. Decrementing never goes below zero, so NFTs
/// staked before the counter existed can still be unstaked.
#[allow(clippy::too_many_arguments)]
pub fn update_total_staked<'info>(
    mpl_core_program: &AccountInfo<'info>,
    collection: &AccountInfo<'info>,
    payer: &AccountInfo<'info>,
    update_authority: &AccountInfo<'info>,
    system_program: &AccountInfo<'info>,
    update_authority_bump: u8,
    increment: bool,
) -> Result<()> {
    let collection_key = collection.key();
    let bump = [update_authority_bump];
    let seeds: &[&[u8]] = &[b"update_authority", collection_key.as_ref(), &bump];

    match fetch_plugin::<BaseCollectionV1, Attributes>(collection, PluginType::Attributes) {
        // No Attributes plugin on the collection yet: add it with the counter.
        Err(_) => {
            let initial: u64 = if increment { 1 } else { 0 };
            AddCollectionPluginV1CpiBuilder::new(mpl_core_program)
                .collection(collection)
                .payer(payer)
                .authority(Some(update_authority))
                .system_program(system_program)
                .plugin(Plugin::Attributes(Attributes {
                    attribute_list: vec![Attribute {
                        key: TOTAL_STAKED_KEY.to_string(),
                        value: initial.to_string(),
                    }],
                }))
                .init_authority(PluginAuthority::UpdateAuthority)
                .invoke_signed(&[seeds])?;
        }
        Ok((_, attributes, _)) => {
            let mut attribute_list = attributes.attribute_list;
            let mut found = false;

            for attribute in attribute_list.iter_mut() {
                if attribute.key == TOTAL_STAKED_KEY {
                    let current: u64 = attribute
                        .value
                        .parse()
                        .map_err(|_| StakingError::InvalidTotalStaked)?;
                    let updated = if increment {
                        current.checked_add(1).ok_or(StakingError::Overflow)?
                    } else {
                        current.saturating_sub(1)
                    };
                    attribute.value = updated.to_string();
                    found = true;
                }
            }

            if !found {
                attribute_list.push(Attribute {
                    key: TOTAL_STAKED_KEY.to_string(),
                    value: if increment { "1" } else { "0" }.to_string(),
                });
            }

            UpdateCollectionPluginV1CpiBuilder::new(mpl_core_program)
                .collection(collection)
                .payer(payer)
                .authority(Some(update_authority))
                .system_program(system_program)
                .plugin(Plugin::Attributes(Attributes { attribute_list }))
                .invoke_signed(&[seeds])?;
        }
    }

    Ok(())
}