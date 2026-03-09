use std::net::Ipv6Addr;

use nixho_config::Ipv6Prefix;

/// Compute the base address of the customer block for a given allocation index.
///
/// Layout (P = prefix length, C = customer length):
///   bits  0..(P-1):   fixed prefix
///   bits  P..(C-1):   allocation index  (C−P bits)
///   bits  C..127:     host part (zero for the base address)
pub fn compute_address(prefix: &Ipv6Prefix, index: u64) -> Ipv6Addr {
    let base = u128::from(prefix.addr) & prefix_mask(prefix.prefix_len);
    let host_bits = 128 - prefix.customer_len as u32;
    let index_shifted = (index as u128) << host_bits;
    Ipv6Addr::from(base | index_shifted)
}

/// Extract the allocation index from an address that belongs to the given
/// prefix. Returns `None` if the address is outside the prefix.
pub fn extract_index(prefix: &Ipv6Prefix, addr: Ipv6Addr) -> Option<u64> {
    let addr_u128 = u128::from(addr);
    let base_u128 = u128::from(prefix.addr) & prefix_mask(prefix.prefix_len);
    if addr_u128 & prefix_mask(prefix.prefix_len) != base_u128 {
        return None;
    }
    let host_bits = 128 - prefix.customer_len as u32;
    let raw = (addr_u128 >> host_bits) as u64;
    let idx_bits = prefix.index_bits();
    let mask = index_mask(idx_bits);
    Some(raw & mask)
}

/// Check whether `addr` is the base address (host bits == 0) of a customer
/// block within the given prefix.
pub fn is_base_of_block(prefix: &Ipv6Prefix, addr: Ipv6Addr) -> bool {
    let a = u128::from(addr);
    let host_bits = 128 - prefix.customer_len as u32;
    let host_mask = if host_bits == 0 {
        0u128
    } else {
        (1u128 << host_bits) - 1
    };
    extract_index(prefix, addr).is_some() && (a & host_mask) == 0
}

/// Check whether `addr` falls anywhere inside the given prefix.
pub fn is_in_prefix(prefix: &Ipv6Prefix, addr: Ipv6Addr) -> bool {
    let a = u128::from(addr);
    let b = u128::from(prefix.addr);
    let mask = prefix_mask(prefix.prefix_len);
    (a & mask) == (b & mask)
}

fn prefix_mask(len: u8) -> u128 {
    if len == 0 {
        0
    } else if len >= 128 {
        !0u128
    } else {
        !0u128 << (128 - len as u32)
    }
}

fn index_mask(bits: u32) -> u64 {
    if bits == 0 {
        0
    } else if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prefix64() -> Ipv6Prefix {
        Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 96).unwrap()
    }

    fn prefix48() -> Ipv6Prefix {
        Ipv6Prefix::new("2001:db8:abcd::".parse().unwrap(), 48, 96).unwrap()
    }

    // --- /64 prefix (32-bit index, same as before) ---

    #[test]
    fn p64_first_allocation() {
        let addr = compute_address(&prefix64(), 0);
        assert_eq!(addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 0, 0, 0));
    }

    #[test]
    fn p64_second_allocation() {
        let addr = compute_address(&prefix64(), 1);
        assert_eq!(addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 1, 0, 0));
    }

    #[test]
    fn p64_large_index() {
        let addr = compute_address(&prefix64(), 0x0001_0002);
        assert_eq!(addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 1, 2, 0, 0));
    }

    #[test]
    fn p64_max_index() {
        let addr = compute_address(&prefix64(), u32::MAX as u64);
        assert_eq!(addr, Ipv6Addr::new(0xfd00, 1, 0, 0, 0xffff, 0xffff, 0, 0));
    }

    #[test]
    fn p64_extract_roundtrip() {
        let p = prefix64();
        for idx in [0u64, 1, 42, 1000, 0xdead_beef, u32::MAX as u64] {
            let addr = compute_address(&p, idx);
            assert_eq!(extract_index(&p, addr), Some(idx));
        }
    }

    #[test]
    fn p64_extract_wrong_prefix() {
        let other = Ipv6Prefix::new("fd00:2::".parse().unwrap(), 64, 96).unwrap();
        let addr = compute_address(&prefix64(), 1);
        assert_eq!(extract_index(&other, addr), None);
    }

    #[test]
    fn p64_is_base_true() {
        let addr = compute_address(&prefix64(), 42);
        assert!(is_base_of_block(&prefix64(), addr));
    }

    #[test]
    fn p64_is_base_false_nonzero_host() {
        let addr = Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 42, 0, 1);
        assert!(!is_base_of_block(&prefix64(), addr));
    }

    #[test]
    fn p64_in_prefix_check() {
        let p = prefix64();
        let addr = Ipv6Addr::new(0xfd00, 1, 0, 0, 0xff, 0xff, 0xab, 0xcd);
        assert!(is_in_prefix(&p, addr));
        let outside = Ipv6Addr::new(0xfd00, 2, 0, 0, 0, 0, 0, 1);
        assert!(!is_in_prefix(&p, outside));
    }

    // --- /48 prefix (48-bit index) ---

    #[test]
    fn p48_first_allocation() {
        let addr = compute_address(&prefix48(), 0);
        assert_eq!(addr, Ipv6Addr::new(0x2001, 0xdb8, 0xabcd, 0, 0, 0, 0, 0));
    }

    #[test]
    fn p48_index_occupies_extra_bits() {
        // With /48 the index fills bits 48..95 (48 bits).
        // Index 1 should appear at bit 32 (shifted left by 32).
        let addr = compute_address(&prefix48(), 1);
        assert_eq!(addr, Ipv6Addr::new(0x2001, 0xdb8, 0xabcd, 0, 0, 1, 0, 0));

        // Larger index spills into the /48 host space (bits 48..63)
        let addr2 = compute_address(&prefix48(), 0x1_0000_0000);
        let expected = Ipv6Addr::new(0x2001, 0xdb8, 0xabcd, 1, 0, 0, 0, 0);
        assert_eq!(addr2, expected);
    }

    #[test]
    fn p48_extract_roundtrip() {
        let p = prefix48();
        for idx in [0u64, 1, 0xFFFF_FFFF, 0x1_0000_0000, 0xFFFF_FFFF_FFFF] {
            let addr = compute_address(&p, idx);
            assert_eq!(extract_index(&p, addr), Some(idx));
        }
    }

    #[test]
    fn p48_is_base() {
        let p = prefix48();
        let addr = compute_address(&p, 0x1234);
        assert!(is_base_of_block(&p, addr));
    }

    // --- Prefix bits are preserved ---

    #[test]
    fn prefix_bits_preserved() {
        let p = Ipv6Prefix::new("2001:db8:abcd:ef01::".parse().unwrap(), 64, 96).unwrap();
        let addr = compute_address(&p, 7);
        assert_eq!(extract_index(&p, addr), Some(7));
        assert!(is_in_prefix(&p, addr));
    }
}
