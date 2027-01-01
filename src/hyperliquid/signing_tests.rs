//! Hashes and signatures against the official Python SDK (`hyperliquid-python-sdk`, MIT).
//!
//! The key is the one the SDK's own tests publish; it is worth nothing. Values marked "published"
//! are copied from `tests/signing_test.py`. The others were made on 2026-12-29 by calling the
//! SDK's `action_hash` and `sign_l1_action` with the same key, for the parts its tests leave out:
//! an order that expires, one for a sub-account, and cancels.

use super::*;
use crate::hyperliquid::action::{self, OrderTerms, Tif, Working};
use crate::model::types::{Side, TriggerRole};

const KEY: &str = "0x0123456789012345678901234567890123456789012345678901234567890123";
const SUB_ACCOUNT: &str = "0x1719884eb866cb12b2287399b15f7db5e7d775ea";

fn wallet() -> ApiWallet {
    ApiWallet::parse(KEY).unwrap()
}

fn envelope(nonce: u64) -> Envelope {
    Envelope {
        nonce,
        sub_account: None,
        expires_after: None,
    }
}

fn check(action: &Node, envelope: &Envelope, chain: Chain, r: &str, s: &str, v: u8) {
    let signature = wallet().sign(chain, action, envelope);
    assert_eq!(
        (signature.r.as_str(), signature.s.as_str(), signature.v),
        (r, s, v),
        "{chain:?} {envelope:?}"
    );
    let hash = signing_hash(chain, &action_hash(action, envelope));
    assert_eq!(recover(&hash, &signature), Some(wallet().address()));
}

/// The action the SDK's tests use where the action does not matter.
fn dummy() -> Node {
    Node::Map(vec![
        ("type", Node::text("dummy")),
        ("num", Node::Number(100_000_000_000)),
    ])
}

/// The SDK's test order: buy 100 at 100, good until cancelled. It has no client id, which this
/// adapter always sends, so the field is taken out.
fn sdk_order(cloid: Option<&str>) -> Node {
    let mut node = action::place(&OrderTerms {
        asset: 1,
        side: Side::Buy,
        price: "100".parse().unwrap(),
        size: "100".parse().unwrap(),
        reduce_only: false,
        working: Working::Limit(Tif::Gtc),
        cloid: cloid.unwrap_or_default().to_owned(),
    });
    if cloid.is_none() {
        without_client_id(&mut node);
    }
    node
}

fn without_client_id(node: &mut Node) {
    let Node::Map(fields) = node else {
        unreachable!()
    };
    let Node::List(orders) = &mut fields[1].1 else {
        unreachable!()
    };
    let Node::Map(order) = &mut orders[0] else {
        unreachable!()
    };
    order.retain(|(name, _)| *name != "c");
}

#[test]
fn the_hash_of_an_order_matches_production() {
    // Published: `test_phantom_agent_creation_matches_production`.
    let mut order = action::place(&OrderTerms {
        asset: 4,
        side: Side::Buy,
        price: "1670.1".parse().unwrap(),
        size: "0.0147".parse().unwrap(),
        reduce_only: false,
        working: Working::Limit(Tif::Ioc),
        cloid: String::new(),
    });
    without_client_id(&mut order);
    assert_eq!(
        hex(&action_hash(&order, &envelope(1_677_777_606_040))),
        "0x0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908"
    );
}

#[test]
fn any_action_signs_as_published() {
    check(
        &dummy(),
        &envelope(0),
        Chain::Mainnet,
        "0x53749d5b30552aeb2fca34b530185976545bb22d0b3ce6f62e31be961a59298",
        "0x755c40ba9bf05223521753995abb2f73ab3229be8ec921f350cb447e384d8ed8",
        27,
    );
    check(
        &dummy(),
        &envelope(0),
        Chain::Testnet,
        "0x542af61ef1f429707e3c76c5293c80d01f74ef853e34b76efffcb57e574f9510",
        "0x17b8b32f086e8cdede991f1e2c529f5dd5297cbe8128500e00cbaf766204a613",
        28,
    );
}

#[test]
fn an_action_for_a_sub_account_signs_as_published() {
    let envelope = Envelope {
        sub_account: Address::parse(SUB_ACCOUNT),
        ..envelope(0)
    };
    check(
        &dummy(),
        &envelope,
        Chain::Mainnet,
        "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239",
        "0x4d402be7396ce74fbba3795769cda45aec00dc3125a984f2a9f23177b190da2c",
        28,
    );
    check(
        &dummy(),
        &envelope,
        Chain::Testnet,
        "0xe281d2fb5c6e25ca01601f878e4d69c965bb598b88fac58e475dd1f5e56c362b",
        "0x7ddad27e9a238d045c035bc606349d075d5c5cd00a6cd1da23ab5c39d4ef0f60",
        27,
    );
}

#[test]
fn an_order_signs_as_published_with_and_without_a_client_id() {
    check(
        &sdk_order(None),
        &envelope(0),
        Chain::Mainnet,
        "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e",
        "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e",
        28,
    );
    check(
        &sdk_order(None),
        &envelope(0),
        Chain::Testnet,
        "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54",
        "0x6b53878fc99d26047f4d7e8c90eb98955a109f44209163f52d8dc4278cbbd9f5",
        27,
    );
    let with_id = sdk_order(Some("0x00000000000000000000000000000001"));
    check(
        &with_id,
        &envelope(0),
        Chain::Mainnet,
        "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3",
        "0x3c61f667e747404fe7eea8f90ab0e76cc12ce60270438b2058324681a00116da",
        27,
    );
    check(
        &with_id,
        &envelope(0),
        Chain::Testnet,
        "0xeba0664bed2676fc4e5a743bf89e5c7501aa6d870bdb9446e122c9466c5cd16d",
        "0x7f3e74825c9114bc59086f1eebea2928c190fdfbfde144827cb02b85bbe90988",
        28,
    );
}

fn spot_order() -> Node {
    action::place(&OrderTerms {
        asset: 10_107,
        side: Side::Buy,
        price: "63.6110".parse().unwrap(),
        size: "1.250".parse().unwrap(),
        reduce_only: false,
        working: Working::Limit(Tif::Alo),
        cloid: "0x0123456789abcdef0123456789abcdef".to_owned(),
    })
}

#[test]
fn an_order_that_expires_signs_as_the_sdk_does() {
    let expiring = Envelope {
        expires_after: Some(1_700_000_060_000),
        ..envelope(1_700_000_000_000)
    };
    assert_eq!(
        hex(&action_hash(&spot_order(), &expiring)),
        "0xd467fcb71a395fcebe533ecdb56c5a049578b816e260fdb20feecc8013051b54"
    );
    check(
        &spot_order(),
        &expiring,
        Chain::Mainnet,
        "0xd0b5af3bacf0d224e239a8f349ab2fed0a0714d1edb7348f83b6430062bba449",
        "0x4a5a345e687c8c1b61d0fce64664a00aba865e2543deb6a59bd568f691769ba4",
        27,
    );
    let for_sub_account = Envelope {
        sub_account: Address::parse(SUB_ACCOUNT),
        ..expiring
    };
    check(
        &spot_order(),
        &for_sub_account,
        Chain::Mainnet,
        "0xc1245706a15bcab9fe51da38c0d2ce585e349da2b6d56e8a4ed7c43077eb4541",
        "0x79d57ee9a7088419b3d3020044fcdd453f1428176d046bf0f1a1109fd9206637",
        28,
    );
    check(
        &spot_order(),
        &for_sub_account,
        Chain::Testnet,
        "0xdf6d9d92c25cc7d3170f9761d239c6271753d43cd80784e9a29dfb993bb6dd68",
        "0x7d00f127dd80cd609ca95f080ad6739ae4630c2213e7506f172ff41125a396f0",
        28,
    );
}

#[test]
fn cancels_sign_as_the_sdk_does() {
    let cancels = action::cancel(&[(10_107, 645_329_477_169), (10_000, 7)]);
    check(
        &cancels,
        &envelope(1_700_000_000_001),
        Chain::Mainnet,
        "0x22ed33517d18aaa506b982fad8aa62157284ea4643a643cfa8a18965622060f6",
        "0x5aa98bfa0f71e8c5e68886ed6430d4ba30c074ee44e8a89d02a9411f149db64b",
        27,
    );
    check(
        &cancels,
        &Envelope {
            sub_account: Address::parse(SUB_ACCOUNT),
            ..envelope(1_700_000_000_001)
        },
        Chain::Testnet,
        "0x45ad0900438f7b9a173ea16c7f699cdad1f77a5fe8f5b5abfff5aa2b6f3f4492",
        "0x16d3dbe01ac4e3ef7e7bc0b14cfb2df4415adc098024c0d8f63248c6d8d0e1ae",
        28,
    );
}

#[test]
fn a_changed_action_is_signed_by_somebody_else_as_far_as_the_exchange_can_tell() {
    let signature = wallet().sign(Chain::Mainnet, &spot_order(), &envelope(1));
    let other = signing_hash(Chain::Mainnet, &action_hash(&spot_order(), &envelope(2)));
    assert_ne!(recover(&other, &signature), Some(wallet().address()));
    let testnet = signing_hash(Chain::Testnet, &action_hash(&spot_order(), &envelope(1)));
    assert_ne!(recover(&testnet, &signature), Some(wallet().address()));
}

#[test]
fn a_key_is_read_with_or_without_its_prefix_and_gives_the_wallets_address() {
    let address = "0x14791697260e4c9a71f18484c9f997b308e59325";
    assert_eq!(wallet().address().to_string(), address);
    let bare = ApiWallet::parse(&format!("  {} ", &KEY[2..])).unwrap();
    assert_eq!(bare.address().to_string(), address);
}

#[test]
fn a_key_that_is_not_one_is_refused_without_repeating_it() {
    let zero = "0".repeat(64);
    // The order of the curve: one too large.
    let order = "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141";
    for bad in ["", "0x", "deadbeefcafe", zero.as_str(), order, &KEY[..65]] {
        let error = ApiWallet::parse(bad).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
        let shown = format!("{error:?}");
        assert!(bad.len() < 6 || !shown.contains(bad), "{shown}");
    }
    assert!(ApiWallet::parse(&format!("{}zz", &KEY[..64])).is_err());
    assert!(ApiWallet::parse(&"é".repeat(32)).is_err());
}

#[test]
fn the_key_is_never_printed() {
    let shown = format!("{:?}", wallet());
    assert!(!shown.contains(&KEY[2..]) && shown.contains("0x1479"));
    let signature = wallet().sign(Chain::Mainnet, &dummy(), &envelope(0));
    assert!(!format!("{signature:?}").contains(&signature.r));
}

#[test]
fn an_address_is_read_in_one_case_or_with_a_right_checksum() {
    let checksummed = "0x14791697260E4c9A71f18484C9f997B308e59325";
    let lower = checksummed.to_lowercase();
    assert_eq!(Address::parse(checksummed).unwrap().to_string(), lower);
    assert_eq!(Address::parse(&lower).unwrap().checksummed(), checksummed);
    assert!(Address::parse(&format!("0x{}", checksummed[2..].to_uppercase())).is_some());
    // One letter in the wrong case: a mistyped address.
    assert!(Address::parse("0x14791697260e4c9A71f18484C9f997B308e59325").is_none());
    for bad in [
        "",
        "0x",
        &lower[2..],
        &lower[..41],
        "0x14791697260e4c9a71f18484c9f997b308e5932g",
    ] {
        assert!(Address::parse(bad).is_none(), "{bad}");
    }
    assert_eq!(Address::parse(&lower).unwrap().short(), "0x1479…9325");
}

/// An order on a perpetual, as the SDK is given it.
fn perp_order(asset: u64, side: Side, price: &str, size: &str, working: Working) -> Node {
    action::place(&OrderTerms {
        asset,
        side,
        price: price.parse().unwrap(),
        size: size.parse().unwrap(),
        reduce_only: true,
        working,
        cloid: "0x0123456789abcdef0123456789abcdef".to_owned(),
    })
}

/// Published with the SDK: a stop on asset 1, buy 100 at 100, trigger 103. It is not reduce only
/// and has no client id, neither of which this adapter ever sends.
#[test]
fn a_trigger_order_signs_as_published() {
    let mut node = action::place(&OrderTerms {
        asset: 1,
        side: Side::Buy,
        price: "100".parse().unwrap(),
        size: "100".parse().unwrap(),
        reduce_only: false,
        working: Working::Trigger {
            price: "103".parse().unwrap(),
            role: TriggerRole::StopLoss,
        },
        cloid: String::new(),
    });
    without_client_id(&mut node);
    check(
        &node,
        &envelope(0),
        Chain::Mainnet,
        "0x98343f2b5ae8e26bb2587daad3863bc70d8792b09af1841b6fdd530a2065a3f9",
        "0x6b5bb6bb0633b710aa22b721dd9dee6d083646a5f8e581a20b545be6c1feb405",
        27,
    );
    check(
        &node,
        &envelope(0),
        Chain::Testnet,
        "0x971c554d917c44e0e1b6cc45d8f9404f32172a9d3b3566262347d0302896a2e4",
        "0x206257b104788f80450f8e786c329daa589aa0b32ba96948201ae556d5637eac",
        28,
    );
}

/// Made with the official SDK, offline: what this adapter sends for a position.
#[test]
fn orders_on_a_position_and_changes_of_leverage_sign_as_the_sdk_does() {
    let expiring = Envelope {
        expires_after: Some(1_700_000_060_000),
        ..envelope(1_700_000_000_000)
    };
    let for_sub_account = Envelope {
        sub_account: Address::parse(SUB_ACCOUNT),
        ..expiring
    };
    let trigger = |price: &str, role| Working::Trigger {
        price: price.parse().unwrap(),
        role,
    };
    let stop = perp_order(
        3,
        Side::Sell,
        "76500.0",
        "0.0125",
        trigger("85000.0", TriggerRole::StopLoss),
    );
    let take = perp_order(
        110_000,
        Side::Buy,
        "440",
        "1.50",
        trigger("400", TriggerRole::TakeProfit),
    );
    let close = perp_order(3, Side::Sell, "85505", "0.0125", Working::Limit(Tif::Ioc));
    let cross = action::update_leverage(3, true, 20);
    let isolated = action::update_leverage(110_000, false, 3);
    check(
        &stop,
        &expiring,
        Chain::Mainnet,
        "0x1ab1b2802ea644162dfc32a8b1a992ecc297b97a7bdcafa2ccbb4584a76139bc",
        "0x1c85a6fe029887f459b7ca67ddeaba31cf3d8d99f6d88d19d44905cddb99de60",
        27,
    );
    check(
        &stop,
        &expiring,
        Chain::Testnet,
        "0x325ab7555ed3783a2394dc48a77339ce24ef189774620e239b2a7703d870194d",
        "0x55d94b1cf764f91d9d917967775273085d13f47662b186cb00ed29bd7b0d5ef5",
        27,
    );
    check(
        &take,
        &for_sub_account,
        Chain::Mainnet,
        "0x5df33bd22329d32bc5cd9bf871274925efed13923681b05c0cb336047c59c6d8",
        "0x8a3521a968f566d60098e2a6d48967dee86bddc822fe1d25726a10a81fc04b2",
        28,
    );
    check(
        &take,
        &for_sub_account,
        Chain::Testnet,
        "0x1f7e94f3f6dec65bb3e06865517fba2211e11608b947e5b0030e48cf73fb12f9",
        "0x4dd475b381402cc3f680877b0597c1da4cdfb5a7b4fb2bf1841184be963c3b52",
        28,
    );
    check(
        &close,
        &expiring,
        Chain::Mainnet,
        "0xc3c21e9896b1a22e601da04ee01001a9569fbe984ed68f9559a1d000c582dfea",
        "0x2624459ceedc8285c3aeee232176fe28f763c32a99dce99197b6589d94a81d91",
        27,
    );
    check(
        &close,
        &expiring,
        Chain::Testnet,
        "0xc1f505a5fb4478d74bffa22eebeb5e8b0b31bc5a8b50ee2dc396dface5014242",
        "0x4dd4da4670ebb3dc61c5ade7e2a92860072175c6d4156e19274d02522684632",
        27,
    );
    check(
        &cross,
        &expiring,
        Chain::Mainnet,
        "0xd9a76947db0de0783f2f77a73e6fbc4f6927794f5f635d7fa5e156621238ac5a",
        "0x2f02e27107e6cb0ee3d16471e49943723a7fc8604f4576b993f3999b08e4ae7c",
        27,
    );
    check(
        &cross,
        &expiring,
        Chain::Testnet,
        "0x4a9899f4807163f7de3a49e93dc0630da84641191f6fdb307c5fa3ecd81e0c43",
        "0x3dc684771b8ddd5b8260465a59a2356876be5a4d0512a75cc424060cffa69f91",
        28,
    );
    check(
        &isolated,
        &for_sub_account,
        Chain::Mainnet,
        "0x8944197f998a536b2a8a2acae8cb12c69a6cbfd8f6d54fade697876596a21097",
        "0x12b23b225254fddf5eeb333d46d5222444a034f6c1dc2f725482474865f81dad",
        28,
    );
    check(
        &isolated,
        &for_sub_account,
        Chain::Testnet,
        "0x1b1cc89a70739804bc5cc9b10565213cab8176cf8a2a2d66c7d69b58b41ff157",
        "0x743f6ea86b6504449a64aad6f3c6de442b723eb0607304af16eee2d7af6b50ff",
        28,
    );
}
