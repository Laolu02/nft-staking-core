import * as anchor from "@coral-xyz/anchor";
import { AnchorProvider } from "@coral-xyz/anchor";
import { assert } from "chai";
import {
  ASSOCIATED_TOKEN_PROGRAM_ID,
  TOKEN_PROGRAM_ID,
  getAccount,
  getAssociatedTokenAddressSync,
  getMint,
} from "@solana/spl-token";
import { Keypair, PublicKey, SystemProgram,  SYSVAR_CLOCK_PUBKEY, } from "@solana/web3.js";
import { MPL_CORE_PROGRAM_ID as MPL_CORE_ID_RAW, fetchAsset, fetchCollection, mplCore } from "@metaplex-foundation/mpl-core";
import { publicKey as umiPublicKey } from "@metaplex-foundation/umi";
import { createUmi } from "@metaplex-foundation/umi-bundle-defaults";

// Run against a local validator with the MPL Core program loaded
// (e.g. a [[test.genesis]] entry in Anchor.toml). Tests in this file share
// state and MUST run in order: stake -> claim -> unstake -> burn-gap.

// mpl-core exports the program id as a Umi public key (a plain string),
// not a web3.js PublicKey. Normalise it once.
const MPL_CORE_PROGRAM_ID = new PublicKey(MPL_CORE_ID_RAW.toString());

describe("nft-staking-core: collection, staking, rewards and burn", function () {
  this.timeout(120_000);

  const provider = AnchorProvider.env();
  anchor.setProvider(provider);

  // Deliberately untyped: Program<any> still instantiates Anchor's generic
  // method types per call and triggers TS2589 ("excessively deep").
  const program: any = anchor.workspace.NftStakingCore;
  const admin = provider.wallet.publicKey;
  const collection = Keypair.generate();
  const nft = Keypair.generate();
  const burnTestNft = Keypair.generate();

  const pointsPerStake = 100;
  const freezePeriodDays = 1;
  const secondsPerDay = 86_400;
  const assumedSecondsPerSlot = 0.4;

  let updateAuthority: PublicKey;
  let config: PublicKey;
  let rewardsMint: PublicKey;
  let userRewardsAta: PublicKey;

  function deriveAccounts() {
    [updateAuthority] = PublicKey.findProgramAddressSync(
      [Buffer.from("update_authority"), collection.publicKey.toBuffer()],
      program.programId,
    );
    [config] = PublicKey.findProgramAddressSync(
      [Buffer.from("config"), collection.publicKey.toBuffer()],
      program.programId,
    );
    [rewardsMint] = PublicKey.findProgramAddressSync(
      [Buffer.from("rewards"), config.toBuffer()],
      program.programId,
    );
    userRewardsAta = getAssociatedTokenAddressSync(rewardsMint, admin);
  }

  // Advances the validator clock by whole days and verifies the *timestamp*
  // actually moved, because the program's freeze/reward logic depends on
  // Clock::unix_timestamp, not on the slot number.
  
async function warpDays(days: number) {
    // Read the Clock sysvar.
    const clockAccount = await provider.connection.getAccountInfo(
        SYSVAR_CLOCK_PUBKEY,
        "confirmed",
    );

    if (!clockAccount) {
        throw new Error("Unable to fetch Solana Clock sysvar");
    }

    // Clock layout: unix_timestamp is an i64 at byte offset 32.
    const currentTimestamp = Number(
        clockAccount.data.readBigInt64LE(32),
    );

    // Surfpool expects Unix timestamps in milliseconds.
    const targetTimestamp =
        (currentTimestamp + days * secondsPerDay) * 1000;

    const response = await (provider.connection as any)._rpcRequest(
        "surfnet_timeTravel",
        [
        {
            absoluteTimestamp: targetTimestamp,
        },
        ],
    );

    if (response?.error) {
        throw new Error(
        `Surfpool time travel failed: ${JSON.stringify(response.error)}`,
        );
    }

    if (!response?.result) {
        throw new Error("Surfpool did not return time-travel confirmation");
    }

    // Confirm that the Clock sysvar reflects the requested time.
    const updatedClock = await provider.connection.getAccountInfo(
        SYSVAR_CLOCK_PUBKEY,
        "confirmed",
    );

    if (!updatedClock) {
        throw new Error("Unable to read updated Clock sysvar");
    }

    const updatedTimestamp = Number(
        updatedClock.data.readBigInt64LE(32),
    );

    if (updatedTimestamp < currentTimestamp + days * secondsPerDay) {
        throw new Error(
        `Clock did not advance sufficiently. Expected at least ${
            currentTimestamp + days * secondsPerDay
        }, got ${updatedTimestamp}`,
        );
    }

    console.log(
        `Time traveled ${days} day(s).`,
        `Previous: ${currentTimestamp}`,
        `Updated: ${updatedTimestamp}`,
    );
    }


  async function tokenBalance(): Promise<bigint> {
    const account = await getAccount(provider.connection, userRewardsAta, "confirmed");
    return account.amount;
  }


  // ---- On-chain state readers (via Umi + mpl-core) ----
  const umi = createUmi(provider.connection.rpcEndpoint).use(mplCore());

  async function readAsset(asset: Keypair) {
    return fetchAsset(umi, umiPublicKey(asset.publicKey.toBase58()));
  }

  function attr(list: { key: string; value: string }[] | undefined, key: string) {
    return list?.find((a) => a.key === key)?.value;
  }

  async function totalStaked(): Promise<number> {
    const c = await fetchCollection(umi, umiPublicKey(collection.publicKey.toBase58()));
    const value = attr(c.attributes?.attributeList, "total_staked");
    assert.isDefined(value, "collection must carry a total_staked attribute");
    return Number(value);
  }

  async function assertStakedAndFrozen(asset: Keypair) {
    const a = await readAsset(asset);
    assert.isTrue(a.freezeDelegate?.frozen, "NFT should be frozen");
    assert.equal(attr(a.attributes?.attributeList, "staked"), "true");
    assert.equal(a.owner.toString(), admin.toBase58(), "owner must not change");
  }

  // Matches the program error name against both the Anchor error object
  // and the stringified message (log output).
  async function expectProgramError(action: () => Promise<unknown>, expected: string) {
    let caught: any;
    try {
      await action();
    } catch (error) {
      caught = error;
    }
    assert.isDefined(caught, `Expected program error containing: ${expected}`);
    const code = caught?.error?.errorCode?.code;
    const message = String(caught);
    assert.isTrue(
      code === expected || message.includes(expected),
      `Expected ${expected}, got code=${code} message=${message}`,
    );
  }

  // Account-name sets live in one place. NOTE: claimReward uses different
  // names (owner / asset / rewardMint / userRewardAta) than stake/unstake in
  // the original test; verify these against the IDL.
  const unstakeAccounts = (asset: Keypair) => ({
    user: admin,
    updateAuthority,
    config,
    rewardsMint,
    userRewardsAta,
    nft: asset.publicKey,
    collection: collection.publicKey,
    mplCoreProgram: MPL_CORE_PROGRAM_ID,
    systemProgram: SystemProgram.programId,
    tokenProgram: TOKEN_PROGRAM_ID,
    associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
  });

  const claimAccounts = (asset: Keypair) => ({
    owner: admin,
    config,
    asset: asset.publicKey,
    collection: collection.publicKey,
    updateAuthority,
    rewardMint: rewardsMint,
    userRewardAta: userRewardsAta,
    tokenProgram: TOKEN_PROGRAM_ID,
    associatedTokenProgram: ASSOCIATED_TOKEN_PROGRAM_ID,
    systemProgram: SystemProgram.programId,
    mplCoreProgram: MPL_CORE_PROGRAM_ID,
  });

  async function mintCoreNft(asset: Keypair, name: string) {
    await program.methods
      .mintNft(name, "https://example.com/metadata.json")
      .accounts({
        user: admin,
        nft: asset.publicKey,
        collection: collection.publicKey,
        updateAuthority,
        systemProgram: SystemProgram.programId,
        mplCoreProgram: MPL_CORE_PROGRAM_ID,
      })
      .signers([asset])
      .rpc();
  }

  async function stakeCoreNft(asset: Keypair) {
    await program.methods
      .stake()
      .accounts({
        user: admin,
        updateAuthority,
        config,
        nft: asset.publicKey,
        collection: collection.publicKey,
        mplCoreProgram: MPL_CORE_PROGRAM_ID,
        systemProgram: SystemProgram.programId,
      })
      .rpc();
  }

  before(async () => {
    // Fail fast with a clear message if MPL Core is not loaded.
    const coreInfo = await provider.connection.getAccountInfo(
      MPL_CORE_PROGRAM_ID,
      "confirmed",
    );
    assert.isNotNull(
      coreInfo,
      `MPL Core (${MPL_CORE_PROGRAM_ID.toBase58()}) is not deployed on this validator`,
    );
    assert.isTrue(coreInfo!.executable, "MPL Core account is not executable");

    deriveAccounts();

    // Create a Core collection whose update authority is the program PDA.
    await program.methods
      .createCollection("Staking Test Collection", "https://example.com/collection.json")
      .accounts({
        payer: admin,
        collection: collection.publicKey,
        updateAuthority,
        systemProgram: SystemProgram.programId,
        mplCoreProgram: MPL_CORE_PROGRAM_ID,
      })
      .signers([collection])
      .rpc();

    // Initialize config and the PDA-controlled six-decimal rewards mint.
    await program.methods
      .initializeConfig(pointsPerStake, freezePeriodDays)
      .accounts({
        admin,
        collection: collection.publicKey,
        updateAuthority,
        config,
        rewardsMint,
        systemProgram: SystemProgram.programId,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .rpc();

    await mintCoreNft(nft, "Staking Test NFT");
    await mintCoreNft(burnTestNft, "Burn Delegate Test NFT");
  });

  it("initializes the expected config and rewards mint", async () => {
    const storedConfig = await (program.account as any).config.fetch(config);

    // Compare via string so BN (u64) and number (u8/u32) fields both work.
    assert.equal(storedConfig.pointsPerStake.toString(), String(pointsPerStake));
    assert.equal(storedConfig.freezePeriod.toString(), String(freezePeriodDays));
    assert.equal(
      storedConfig.configBump,
      PublicKey.findProgramAddressSync(
        [Buffer.from("config"), collection.publicKey.toBuffer()],
        program.programId,
      )[1],
    );

    // Verify the mint is what the comments claim, not merely that it exists.
    const mint = await getMint(provider.connection, rewardsMint, "confirmed", TOKEN_PROGRAM_ID);
    assert.equal(mint.decimals, 6, "rewards mint should have 6 decimals");
    assert.isTrue(
      mint.mintAuthority?.equals(config),
      "rewards mint authority should be the config PDA",
    );
  });

  it("rejects staking by an account that does not own the Core asset", async () => {
    const attacker = Keypair.generate();
    const latest = await provider.connection.getLatestBlockhash("confirmed");
    const signature = await provider.connection.requestAirdrop(
      attacker.publicKey,
      1 * anchor.web3.LAMPORTS_PER_SOL,
    );
    await provider.connection.confirmTransaction({ signature, ...latest }, "confirmed");

    await expectProgramError(
      () =>
        program.methods
          .stake()
          .accounts({
            user: attacker.publicKey,
            updateAuthority,
            config,
            nft: nft.publicKey,
            collection: collection.publicKey,
            mplCoreProgram: MPL_CORE_PROGRAM_ID,
            systemProgram: SystemProgram.programId,
          })
          .signers([attacker])
          .rpc(),
      "InvalidOwner",
    );
  });

  it("starts with total_staked = 0 on the collection", async () => {
    assert.equal(await totalStaked(), 0);
  });

  it("stakes the NFT: adds BurnDelegate, freezes it, and increments total_staked", async () => {
    const before = await totalStaked();

    await stakeCoreNft(nft);

    const a = await readAsset(nft);
    // 1. BurnDelegate exists after staking.
    assert.isDefined(a.burnDelegate, "BurnDelegate plugin must exist after stake");
    assert.isTrue(a.freezeDelegate?.frozen, "NFT should be frozen after stake");
    assert.equal(attr(a.attributes?.attributeList, "staked"), "true");

    // 3. total_staked increments on stake.
    assert.equal(await totalStaked(), before + 1);
  });

  it("rejects a second stake while the NFT is already staked", async () => {
    const before = await totalStaked();
    await expectProgramError(() => stakeCoreNft(nft), "AlreadyStaked");
    assert.equal(await totalStaked(), before, "failed stake must not change the counter");
  });

  it("rejects early unstake, then claim pays whole-day rewards and leaves the NFT staked and frozen", async () => {
    // Freeze period must block an immediate unstake.
    await expectProgramError(
      () => program.methods.unstake().accounts(unstakeAccounts(nft)).rpc(),
      "FreezePeriodNotElapsed",
    );

    await warpDays(1);

    const stakedBefore = await totalStaked();
    await program.methods.claimReward().accounts(claimAccounts(nft)).rpc();
    assert.equal(await tokenBalance(), BigInt(pointsPerStake));

    // 2. Claiming leaves the NFT frozen and staked.
    await assertStakedAndFrozen(nft);
    assert.equal(await totalStaked(), stakedBefore, "claim must not change total_staked");

    // Claiming again without another complete day must not mint twice.
    await expectProgramError(
      () => program.methods.claimReward().accounts(claimAccounts(nft)).rpc(),
      "NoRewardsToClaim",
    );
    assert.equal(await tokenBalance(), BigInt(pointsPerStake));
    await assertStakedAndFrozen(nft);
  });

  it("unstakes after another day, pays rewards, thaws the NFT, and decrements total_staked", async () => {
    // Claim advances staked_at by one whole day, so another day is needed to
    // satisfy the freeze period and accrue another reward day.
    await warpDays(1);

    const before = await totalStaked();
    await program.methods.unstake().accounts(unstakeAccounts(nft)).rpc();

    assert.equal(await tokenBalance(), BigInt(pointsPerStake * 2));

    const a = await readAsset(nft);
    assert.isFalse(a.freezeDelegate?.frozen, "NFT should be thawed after unstake");
    assert.equal(attr(a.attributes?.attributeList, "staked"), "false");

    // 4. total_staked decrements on unstake.
    assert.equal(await totalStaked(), before - 1);
  });

  it("burns a staked NFT: mints accrued rewards + burn bonus and decrements total_staked", async () => {
    const BURN_BONUS_MULTIPLIER = 100; // keep in sync with burn_nft.rs

    await stakeCoreNft(burnTestNft);
    assert.isDefined((await readAsset(burnTestNft)).burnDelegate, "BurnDelegate must exist after stake");

    const stakedBefore = await totalStaked();
    const balanceBefore = await tokenBalance();

    await warpDays(1); // one whole day of accrued staking rewards

    await program.methods.burnNft().accounts(unstakeAccounts(burnTestNft)).rpc();

    // 5a. Mints accrued (1 day) + one-time bonus.
    const expected = BigInt(pointsPerStake * 1 + pointsPerStake * BURN_BONUS_MULTIPLIER);
    assert.equal(await tokenBalance(), balanceBefore + expected);

    // 5b. The NFT is gone (Core leaves at most a 1-byte uninitialized account).
    const info = await provider.connection.getAccountInfo(burnTestNft.publicKey, "confirmed");
    assert.isTrue(info === null || info.data.length <= 1, "asset account should be burned");

    // 5c. total_staked decrements.
    assert.equal(await totalStaked(), stakedBefore - 1);
  });
});
