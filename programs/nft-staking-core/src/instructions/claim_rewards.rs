use anchor_lang::prelude::*;
use anchor_spl::{
    associated_token::AssociatedToken,
    token_interface::{mint_to_checked, Mint, MintToChecked, TokenAccount, TokenInterface},
};
use mpl_core::{
    accounts::{BaseAssetV1, BaseCollectionV1},
    fetch_plugin,
    instructions::UpdatePluginV1CpiBuilder,
    types::{Attribute, Attributes, FreezeDelegate, Plugin, PluginType, UpdateAuthority},
    ID as MPL_CORE_ID,
};

use crate::{errors::StakingError, state::Config};

const SECONDS_PER_DAY: i64 = 86_400;

#[derive(Accounts)]
pub struct ClaimReward<'info> {
    #[account(mut)]
    pub owner: Signer<'info>,

    #[account(
        seeds = [b"config", collection.key().as_ref()],
        bump = config.config_bump,
    )]
    pub config: Account<'info, Config>,

   /// CHECK: This is an MPL Core asset account. Its data is deserialized
    /// as BaseAssetV1 in the handler, where ownership and collection
    /// update authority are explicitly validated.
    #[account(mut)]
    pub asset: UncheckedAccount<'info>,

    /// CHECK: This is an MPL Core collection account. Its data is
    /// deserialized as BaseCollectionV1 in the handler, where its
    /// update authority is validated against the update_authority PDA.
    #[account(mut)]
    pub collection: UncheckedAccount<'info>,
    /// CHECK: Validated through PDA seeds.
    #[account(
        seeds = [b"update_authority", collection.key().as_ref()],
        bump,
    )]
    pub update_authority: UncheckedAccount<'info>,

    // Seeds must match init_config / unstake (b"rewards").
    #[account(
        mut,
        seeds = [b"rewards", config.key().as_ref()],
        bump = config.rewards_bump,
        mint::authority = config,
        mint::token_program = token_program,
    )]
    pub reward_mint: InterfaceAccount<'info, Mint>,

    #[account(
        init_if_needed,
        payer = owner,
        associated_token::mint = reward_mint,
        associated_token::authority = owner,
        associated_token::token_program = token_program,
    )]
    pub user_reward_ata: InterfaceAccount<'info, TokenAccount>,

    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
    pub system_program: Program<'info, System>,

    /// CHECK: Address constraint validates MPL Core program.
    #[account(address = MPL_CORE_ID)]
    pub mpl_core_program: UncheckedAccount<'info>,
}

impl<'info> ClaimReward<'info> {
    pub fn claim_rewards(&mut self, bumps: &ClaimRewardBumps) -> Result<()> {
        // The asset must belong to this collection, and the collection must be
        // controlled by our update authority PDA.

        let base_asset = BaseAssetV1::try_from(&self.asset.to_account_info())?;
        let base_collection = BaseCollectionV1::try_from(&self.collection.to_account_info())?;

        // Caller must own the asset, the asset must belong to this collection,
        // and the collection must be controlled by our update authority PDA.
        require!(base_asset.owner == self.owner.key(), StakingError::InvalidOwner);
        require!(
            base_asset.update_authority == UpdateAuthority::Collection(self.collection.key()),
            StakingError::InvalidAuthority
        );
        require!(
            base_collection.update_authority == self.update_authority.key(),
            StakingError::InvalidAuthority
        );

        // Fetch the Attributes plugin; no plugin means the NFT was never staked.
        let (_, attributes, _) = fetch_plugin::<BaseAssetV1, Attributes>(
            &self.asset.to_account_info(),
            PluginType::Attributes,
        )
        .map_err(|_| StakingError::NotStaked)?;

        // Must currently be staked. Unstake resets staked_at to "0", so without
        // this check a claim after unstaking would mint rewards from epoch 0.
        let is_staked = attributes
            .attribute_list
            .iter()
            .any(|a| a.key == "staked" && a.value == "true");
        require!(is_staked, StakingError::NotStaked);

        // Claiming must not be a path to an unfrozen staking state. The claim
        // instruction never modifies this plugin; it also rejects inconsistent
        // state where the NFT is marked staked but is not actually frozen.
        let (_, freeze_delegate, _) = fetch_plugin::<BaseAssetV1, FreezeDelegate>(
            &self.asset.to_account_info(),
            PluginType::FreezeDelegate,
        )
        .map_err(|_| StakingError::AssetNotFrozen)?;
        require!(freeze_delegate.frozen, StakingError::AssetNotFrozen);

        let staked_at: i64 = attributes
            .attribute_list
            .iter()
            .find(|a| a.key == "staked_at")
            .ok_or(StakingError::NotStaked)?
            .value
            .parse()
            .map_err(|_| StakingError::InvalidTimestamp)?;

        let now = Clock::get()?.unix_timestamp;
        require!(now > staked_at, StakingError::InvalidTimestamp);

        let elapsed_seconds = now
            .checked_sub(staked_at)
            .ok_or(StakingError::InvalidTimestamp)?;

        let staked_days = elapsed_seconds
            .checked_div(SECONDS_PER_DAY)
            .ok_or(StakingError::InvalidTimestamp)?;

        require!(staked_days > 0, StakingError::NoRewardsToClaim);

        // Same formula as unstake: whole days * points_per_stake.
        let reward_amount = (staked_days as u64)
            .checked_mul(self.config.points_per_stake as u64)
            .ok_or(StakingError::Overflow)?;

        // Advance staked_at by the whole days paid out, so the leftover partial
        // day is not forfeited by the claim.
        let new_staked_at = staked_at
            .checked_add(
                staked_days
                    .checked_mul(SECONDS_PER_DAY)
                    .ok_or(StakingError::Overflow)?,
            )
            .ok_or(StakingError::Overflow)?;

        // Mint rewards, signed by the config PDA (the mint authority).
        let collection_key = self.collection.key();
        let config_bump = [self.config.config_bump];
        let config_seeds: &[&[u8]] = &[b"config", collection_key.as_ref(), &config_bump];

        mint_to_checked(
            CpiContext::new_with_signer(
                self.token_program.to_account_info(),
                MintToChecked {
                    mint: self.reward_mint.to_account_info(),
                    to: self.user_reward_ata.to_account_info(),
                    authority: self.config.to_account_info(),
                },
                &[config_seeds],
            ),
            reward_amount,
            self.reward_mint.decimals,
        )?;

        // Update only the staked_at attribute, keep everything else as-is.
        let new_attribute_list: Vec<Attribute> = attributes
            .attribute_list
            .into_iter()
            .map(|mut attribute| {
                if attribute.key == "staked_at" {
                    attribute.value = new_staked_at.to_string();
                }
                attribute
            })
            .collect();

        // Sign with the collection update authority PDA.
        let ua_bump = [bumps.update_authority];
        let ua_seeds: &[&[u8]] = &[b"update_authority", collection_key.as_ref(), &ua_bump];

        UpdatePluginV1CpiBuilder::new(&self.mpl_core_program.to_account_info())
            .asset(&self.asset.to_account_info())
            .collection(Some(&self.collection.to_account_info()))
            .payer(&self.owner.to_account_info())
            .authority(Some(&self.update_authority.to_account_info()))
            .system_program(&self.system_program.to_account_info())
            .plugin(Plugin::Attributes(Attributes {
                attribute_list: new_attribute_list,
            }))
            .invoke_signed(&[ua_seeds])?;

        msg!(
            "Claimed {} reward tokens for {} staked day(s).",
            reward_amount, staked_days
        );

        Ok(())
    }
}