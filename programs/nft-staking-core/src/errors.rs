use anchor_lang::error_code;

#[error_code]
pub enum StakingError {
    #[msg("NFT owner key mismatch")]
    InvalidOwner,
    #[msg("Invalid update authority")]
    InvalidAuthority,
    #[msg("NFT already staked")]
    AlreadyStaked,
    #[msg("NFT not staked")]
    NotStaked,
    #[msg("Invalid timestamp value")]
    InvalidTimestamp,
    #[msg("NFT freeze period not elapsed")]
    FreezePeriodNotElapsed,
    #[msg("Overflow")]
    Overflow,
    #[msg("No rewards to claim yet, at least one full day must have elapsed")]
    NoRewardsToClaim,
    #[msg("NFT has no BurnDelegate plugin, it must be (re)staked first")]
    MissingBurnDelegate,
    #[msg("Invalid total_staked attribute value on collection")]
    InvalidTotalStaked,
    #[msg("Staked NFT is not frozen")]
    AssetNotFrozen,
}