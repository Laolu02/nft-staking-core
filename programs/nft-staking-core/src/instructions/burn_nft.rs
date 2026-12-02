use anchor_lang::prelude::*;
use anchor_spl::{
    associated_token::AssociatedToken,
    token_interface::{mint_to_checked, Mint, MintToChecked, TokenAccount, TokenInterface},
};
use mpl_core::{
    accounts::{BaseAssetV1, BaseCollectionV1},
    fetch_plugin,
    instructions::{BurnV1CpiBuilder, UpdatePluginV1CpiBuilder},
    types::{Attributes, BurnDelegate, FreezeDelegate, Plugin, PluginType, UpdateAuthority},
    ID as MPL_CORE_ID,
};

use crate::{errors::StakingError, state::Config, utils::update_total_staked};

const SECONDS_PER_DAY: i64 = 86_400;

/// One-time bonus for burning, expressed as a multiple of `points_per_stake`
/// (i.e. the same as staking for this many days).
const BURN_BONUS_MULTIPLIER: u64 = 100;

#[derive(Accounts)]
pub struct BurnNft<'info> {
    #[account(mut)]
    pub user: Signer<'info>,

    /// CHECK: PDA update authority, validated through seeds.
    #[account(
        seeds = [b"update_authority", collection.key().as_ref()],
        bump
    )]
    pub update_authority: UncheckedAccount<'info>,

    #[account(
        seeds = [b"config", collection.key().as_ref()],
        bump = config.config_bump
    )]
    pub config: Account<'info, Config>,

    #[account(
        mut,
        seeds = [b"rewards", config.key().as_ref()],
        bump = config.rewards_bump
    )]
    pub rewards_mint: InterfaceAccount<'info, Mint>,

    #[account(
        init_if_needed,
        payer = user,
        associated_token::mint = rewards_mint,
        associated_token::authority = user,
        associated_token::token_program = token_program,
    )]
    pub user_rewards_ata: InterfaceAccount<'info, TokenAccount>,

    /// CHECK: Deserialized and validated in the handler; also checked by mpl-core.
    #[account(mut)]
    pub nft: UncheckedAccount<'info>,

    /// CHECK: Deserialized and validated in the handler; also checked by mpl-core.
    #[account(mut)]
    pub collection: UncheckedAccount<'info>,

    /// CHECK: This is the ID of the Metaplex Core program
    #[account(address = MPL_CORE_ID)]
    pub mpl_core_program: UncheckedAccount<'info>,

    pub system_program: Program<'info, System>,
    pub token_program: Interface<'info, TokenInterface>,
    pub associated_token_program: Program<'info, AssociatedToken>,
}

impl<'info> BurnNft<'info> {
    pub fn burn_nft(&mut self, bumps: &BurnNftBumps) -> Result<()> {
        // Verify owner, collection membership and update authority.
        let base_asset = BaseAssetV1::try_from(&self.nft.to_account_info())?;
        let base_collection = BaseCollectionV1::try_from(&self.collection.to_account_info())?;
        require!(base_asset.owner == self.user.key(), StakingError::InvalidOwner);
        require!(
            base_asset.update_authority == UpdateAuthority::Collection(self.collection.key()),
            StakingError::InvalidAuthority
        );
        require!(
            base_collection.update_authority == self.update_authority.key(),
            StakingError::InvalidAuthority
        );

        // The NFT must currently be staked.
        let (_, attributes, _) = fetch_plugin::<BaseAssetV1, Attributes>(
            &self.nft.to_account_info(),
            PluginType::Attributes,
        )
        .map_err(|_| StakingError::NotStaked)?;

        let is_staked = attributes
            .attribute_list
            .iter()
            .any(|a| a.key == "staked" && a.value == "true");
        require!(is_staked, StakingError::NotStaked);

        let staked_at: i64 = attributes
            .attribute_list
            .iter()
            .find(|a| a.key == "staked_at")
            .ok_or(StakingError::NotStaked)?
            .value
            .parse()
            .map_err(|_| StakingError::InvalidTimestamp)?;

        // A valid staked asset must still have its FreezeDelegate active.
        let (_, freeze_delegate, _) = fetch_plugin::<BaseAssetV1, FreezeDelegate>(
            &self.nft.to_account_info(),
            PluginType::FreezeDelegate,
        )
        .map_err(|_| StakingError::AssetNotFrozen)?;
        require!(freeze_delegate.frozen, StakingError::AssetNotFrozen);

        // The program must be able to burn on the owner's behalf.
        fetch_plugin::<BaseAssetV1, BurnDelegate>(
            &self.nft.to_account_info(),
            PluginType::BurnDelegate,
        )
        .map_err(|_| StakingError::MissingBurnDelegate)?;

        // Rewards: accrued staking rewards (whole days, same as unstake) + burn bonus.
        let now = Clock::get()?.unix_timestamp;
        let elapsed_seconds = now
            .checked_sub(staked_at)
            .ok_or(StakingError::InvalidTimestamp)?;
        require!(elapsed_seconds >= 0, StakingError::InvalidTimestamp);
        let staked_days = elapsed_seconds / SECONDS_PER_DAY;

        let points = self.config.points_per_stake as u64;
        let accrued = (staked_days as u64)
            .checked_mul(points)
            .ok_or(StakingError::Overflow)?;
        let bonus = points
            .checked_mul(BURN_BONUS_MULTIPLIER)
            .ok_or(StakingError::Overflow)?;
        let total_reward = accrued.checked_add(bonus).ok_or(StakingError::Overflow)?;

        // Signer seeds.
        let collection_key = self.collection.key();
        let ua_bump = [bumps.update_authority];
        let ua_seeds: &[&[u8]] = &[b"update_authority", collection_key.as_ref(), &ua_bump];
        let config_bump = [self.config.config_bump];
        let config_seeds: &[&[u8]] = &[b"config", collection_key.as_ref(), &config_bump];

        // A frozen asset cannot be burned, so thaw it first.
        UpdatePluginV1CpiBuilder::new(&self.mpl_core_program.to_account_info())
            .asset(&self.nft.to_account_info())
            .collection(Some(&self.collection.to_account_info()))
            .payer(&self.user.to_account_info())
            .authority(Some(&self.update_authority.to_account_info()))
            .system_program(&self.system_program.to_account_info())
            .plugin(Plugin::FreezeDelegate(FreezeDelegate { frozen: false }))
            .invoke_signed(&[ua_seeds])?;

        // Burn the NFT using the BurnDelegate authority (the update authority PDA).
        BurnV1CpiBuilder::new(&self.mpl_core_program.to_account_info())
            .asset(&self.nft.to_account_info())
            .collection(Some(&self.collection.to_account_info()))
            .payer(&self.user.to_account_info())
            .authority(Some(&self.update_authority.to_account_info()))
            .system_program(Some(&self.system_program.to_account_info()))
            .invoke_signed(&[ua_seeds])?;

        // Keep collection-level statistics accurate when a staked NFT is
        // permanently destroyed. Solana transaction atomicity rolls this back
        // if a later operation fails.
        update_total_staked(
            &self.mpl_core_program.to_account_info(),
            &self.collection.to_account_info(),
            &self.user.to_account_info(),
            &self.update_authority.to_account_info(),
            &self.system_program.to_account_info(),
            bumps.update_authority,
            false,
        )?;

        // Mint the reward tokens to the user's ATA, signed by the config PDA.
        mint_to_checked(
            CpiContext::new_with_signer(
                self.token_program.to_account_info(),
                MintToChecked {
                    mint: self.rewards_mint.to_account_info(),
                    to: self.user_rewards_ata.to_account_info(),
                    authority: self.config.to_account_info(),
                },
                &[config_seeds],
            ),
            total_reward,
            self.rewards_mint.decimals,
        )?;

        msg!(
            "Burned staked NFT, minted {} reward tokens ({} accrued + {} bonus).",
            total_reward, accrued, bonus
        );

        Ok(())
    }
}