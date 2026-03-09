use std::net::Ipv6Addr;
use std::str::FromStr;

use hickory_server::authority::MessageResponseBuilder;
use hickory_server::proto::op::{Header, ResponseCode};
use hickory_server::proto::rr::rdata::{A, AAAA, NS, PTR, SOA};
use hickory_server::proto::rr::{LowerName, Name, RData, Record, RecordType};
use hickory_server::server::{Request, RequestHandler, ResponseHandler, ResponseInfo};
use nixho_config::Ipv6Prefix;

use crate::store::DnsStore;

const TTL: u32 = 300;
const SOA_SERIAL: u32 = 1;

pub struct NixhoDnsHandler {
    store: DnsStore,
    zone: Name,
    zone_lower: LowerName,
    ns_name: Name,
    reverse_zone_v6: LowerName,
}

impl NixhoDnsHandler {
    pub fn new(store: DnsStore, zone: Name) -> Self {
        let ns_name = Name::from_str(&format!("ns1.{zone}")).expect("valid NS name");
        let reverse_zone_v6 = LowerName::from(ipv6_reverse_zone(store.prefix()));
        let zone_lower = LowerName::from(zone.clone());
        Self {
            store,
            zone,
            zone_lower,
            ns_name,
            reverse_zone_v6,
        }
    }

    fn soa_record(&self) -> Record {
        let soa = SOA::new(
            self.ns_name.clone(),
            Name::from_str(&format!("hostmaster.{}", self.zone)).expect("valid email name"),
            SOA_SERIAL,
            3600,   // refresh
            900,    // retry
            604800, // expire
            TTL,    // minimum
        );
        Record::from_rdata(self.zone.clone(), TTL, RData::SOA(soa))
    }

    fn ns_record(&self) -> Record {
        Record::from_rdata(self.zone.clone(), TTL, RData::NS(NS(self.ns_name.clone())))
    }

    async fn do_handle_request<R: ResponseHandler>(
        &self,
        request: &Request,
        mut response_handle: R,
    ) -> Result<ResponseInfo, ResponseCode> {
        let info = request.request_info().map_err(|e| {
            tracing::warn!("bad request: {e}");
            ResponseCode::FormErr
        })?;

        let query_name = info.query.name();
        let query_type = info.query.query_type();

        tracing::debug!(
            %query_name, ?query_type, src = %info.src,
            "handling DNS query"
        );

        let builder = MessageResponseBuilder::from_message_request(request);
        let mut header = Header::response_from_request(info.header);
        header.set_authoritative(true);

        // SOA / NS queries for the zone apex
        if *query_name == self.zone_lower {
            return match query_type {
                RecordType::SOA => {
                    let soa = self.soa_record();
                    let response = builder.build(header, [&soa], [], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
                RecordType::NS => {
                    let ns = self.ns_record();
                    let response = builder.build(header, [&ns], [], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
                _ => {
                    header.set_response_code(ResponseCode::NoError);
                    let soa = self.soa_record();
                    let response = builder.build(header, [], [&soa], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
            };
        }

        // Forward lookups: *.zone
        if self.zone_lower.zone_of(query_name) {
            let label = extract_hostname(query_name, &self.zone_lower);
            return match query_type {
                RecordType::AAAA => {
                    let record = self.store.get_or_allocate(&label).map_err(|e| {
                        tracing::error!("allocation failed: {e}");
                        ResponseCode::ServFail
                    })?;
                    let aaaa = Record::from_rdata(
                        Name::from(query_name.clone()),
                        TTL,
                        RData::AAAA(AAAA(record.ipv6_addr)),
                    );
                    let response = builder.build(header, [&aaaa], [], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
                RecordType::A => {
                    let record = self.store.get_record(&label).map_err(|e| {
                        tracing::error!("lookup failed: {e}");
                        ResponseCode::ServFail
                    })?;
                    match record.and_then(|r| r.ipv4_addr) {
                        Some(v4) => {
                            let a_rec = Record::from_rdata(
                                Name::from(query_name.clone()),
                                TTL,
                                RData::A(A(v4)),
                            );
                            let response = builder.build(header, [&a_rec], [], [], []);
                            response_handle
                                .send_response(response)
                                .await
                                .map_err(|_| ResponseCode::ServFail)
                        }
                        None => {
                            let soa = self.soa_record();
                            let response = builder.build(header, [], [&soa], [], []);
                            response_handle
                                .send_response(response)
                                .await
                                .map_err(|_| ResponseCode::ServFail)
                        }
                    }
                }
                _ => {
                    let soa = self.soa_record();
                    let response = builder.build(header, [], [&soa], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
            };
        }

        // Reverse IPv6 lookups: PTR in ip6.arpa
        if query_type == RecordType::PTR && self.reverse_zone_v6.zone_of(query_name) {
            let addr = match parse_ipv6_reverse(query_name) {
                Some(a) => a,
                None => {
                    header.set_response_code(ResponseCode::FormErr);
                    let response = builder.build_no_records(header);
                    return response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail);
                }
            };

            let name = self.store.reverse_lookup_v6(addr).map_err(|e| {
                tracing::error!("reverse lookup failed: {e}");
                ResponseCode::ServFail
            })?;

            return match name {
                Some(hostname) => {
                    let fqdn =
                        Name::from_str(&format!("{hostname}.{}", self.zone)).expect("valid FQDN");
                    let ptr = Record::from_rdata(
                        Name::from(query_name.clone()),
                        TTL,
                        RData::PTR(PTR(fqdn)),
                    );
                    let response = builder.build(header, [&ptr], [], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
                None => {
                    header.set_response_code(ResponseCode::NXDomain);
                    let soa = self.soa_record();
                    let response = builder.build(header, [], [&soa], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
            };
        }

        // Reverse IPv4 lookups: PTR in in-addr.arpa
        let in_addr_arpa = LowerName::from(Name::from_str("in-addr.arpa.").expect("valid name"));
        if query_type == RecordType::PTR && in_addr_arpa.zone_of(query_name) {
            let addr = match parse_ipv4_reverse(query_name) {
                Some(a) => a,
                None => {
                    header.set_response_code(ResponseCode::FormErr);
                    let response = builder.build_no_records(header);
                    return response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail);
                }
            };

            let name = self.store.reverse_lookup_v4(addr).map_err(|e| {
                tracing::error!("reverse lookup failed: {e}");
                ResponseCode::ServFail
            })?;

            return match name {
                Some(hostname) => {
                    let fqdn =
                        Name::from_str(&format!("{hostname}.{}", self.zone)).expect("valid FQDN");
                    let ptr = Record::from_rdata(
                        Name::from(query_name.clone()),
                        TTL,
                        RData::PTR(PTR(fqdn)),
                    );
                    let response = builder.build(header, [&ptr], [], [], []);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
                None => {
                    header.set_response_code(ResponseCode::NXDomain);
                    let response = builder.build_no_records(header);
                    response_handle
                        .send_response(response)
                        .await
                        .map_err(|_| ResponseCode::ServFail)
                }
            };
        }

        // Not our zone
        header.set_response_code(ResponseCode::Refused);
        let response = builder.build_no_records(header);
        response_handle
            .send_response(response)
            .await
            .map_err(|_| ResponseCode::ServFail)
    }
}

#[async_trait::async_trait]
impl RequestHandler for NixhoDnsHandler {
    async fn handle_request<R: ResponseHandler>(
        &self,
        request: &Request,
        response_handle: R,
    ) -> ResponseInfo {
        match self.do_handle_request(request, response_handle).await {
            Ok(info) => info,
            Err(code) => {
                tracing::error!(?code, "handler error");
                let mut h = Header::new();
                h.set_response_code(code);
                ResponseInfo::from(h)
            }
        }
    }
}

/// Extract the hostname label(s) from a query name given the zone.
fn extract_hostname(query_name: &LowerName, zone: &LowerName) -> String {
    let full = query_name.to_string();
    let zone_str = zone.to_string();
    full.strip_suffix(&format!(".{zone_str}"))
        .unwrap_or(&full)
        .to_string()
}

/// Compute the ip6.arpa reverse zone name for a prefix.
/// The number of nibbles in the zone is `prefix_len / 4` (rounded up for
/// non-nibble-aligned lengths, but typical prefixes like /48, /64 are
/// nibble-aligned).
fn ipv6_reverse_zone(prefix: &Ipv6Prefix) -> Name {
    let octets = prefix.addr.octets();
    // Total nibbles covering the prefix (one nibble = 4 bits)
    let nibble_count = (prefix.prefix_len as usize).div_ceil(4);
    let mut nibbles = Vec::with_capacity(nibble_count);
    for &byte in &octets[..nibble_count.div_ceil(2).min(16)] {
        nibbles.push((byte >> 4) & 0xf);
        nibbles.push(byte & 0xf);
    }
    nibbles.truncate(nibble_count);
    nibbles.reverse();
    let labels: String = nibbles.iter().map(|n| format!("{n:x}.")).collect();
    Name::from_str(&format!("{labels}ip6.arpa.")).expect("valid reverse zone name")
}

/// Parse a full ip6.arpa PTR name back to an IPv6 address.
fn parse_ipv6_reverse(name: &LowerName) -> Option<Ipv6Addr> {
    let s = name.to_string();
    let s = s.strip_suffix(".ip6.arpa.")?;
    let nibble_strs: Vec<&str> = s.split('.').collect();
    if nibble_strs.len() != 32 {
        return None;
    }
    let mut octets = [0u8; 16];
    for (i, nibble_str) in nibble_strs.iter().rev().enumerate() {
        let nibble = u8::from_str_radix(nibble_str, 16).ok()?;
        let byte_idx = i / 2;
        if i % 2 == 0 {
            octets[byte_idx] |= nibble << 4;
        } else {
            octets[byte_idx] |= nibble;
        }
    }
    Some(Ipv6Addr::from(octets))
}

/// Parse an in-addr.arpa PTR name back to an IPv4 address.
fn parse_ipv4_reverse(name: &LowerName) -> Option<std::net::Ipv4Addr> {
    let s = name.to_string();
    let s = s.strip_suffix(".in-addr.arpa.")?;
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let a: u8 = parts[3].parse().ok()?;
    let b: u8 = parts[2].parse().ok()?;
    let c: u8 = parts[1].parse().ok()?;
    let d: u8 = parts[0].parse().ok()?;
    Some(std::net::Ipv4Addr::new(a, b, c, d))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_zone_64() {
        let prefix = Ipv6Prefix::new("fd00:1::".parse().unwrap(), 64, 96).unwrap();
        let zone = ipv6_reverse_zone(&prefix);
        assert_eq!(
            zone.to_string(),
            "0.0.0.0.0.0.0.0.1.0.0.0.0.0.d.f.ip6.arpa."
        );
    }

    #[test]
    fn reverse_zone_48() {
        let prefix = Ipv6Prefix::new("2001:db8:abcd::".parse().unwrap(), 48, 96).unwrap();
        let zone = ipv6_reverse_zone(&prefix);
        assert_eq!(zone.to_string(), "d.c.b.a.8.b.d.0.1.0.0.2.ip6.arpa.");
    }

    #[test]
    fn parse_ipv6_reverse_roundtrip() {
        let addr = Ipv6Addr::new(0xfd00, 1, 0, 0, 0, 1, 0, 0);
        let reverse_name = {
            let octets = addr.octets();
            let mut nibbles = Vec::with_capacity(32);
            for &byte in &octets {
                nibbles.push((byte >> 4) & 0xf);
                nibbles.push(byte & 0xf);
            }
            nibbles.reverse();
            let labels: String = nibbles.iter().map(|n| format!("{n:x}.")).collect();
            LowerName::from(Name::from_str(&format!("{labels}ip6.arpa.")).unwrap())
        };
        assert_eq!(parse_ipv6_reverse(&reverse_name), Some(addr));
    }

    #[test]
    fn parse_ipv4_reverse_works() {
        let name = LowerName::from(Name::from_str("100.1.168.192.in-addr.arpa.").unwrap());
        assert_eq!(
            parse_ipv4_reverse(&name),
            Some(std::net::Ipv4Addr::new(192, 168, 1, 100))
        );
    }

    #[test]
    fn extract_hostname_simple() {
        let zone = LowerName::from(Name::from_str("nixho.st.").unwrap());
        let query = LowerName::from(Name::from_str("host1.nixho.st.").unwrap());
        assert_eq!(extract_hostname(&query, &zone), "host1");
    }

    #[test]
    fn zone_of_check() {
        let zone = LowerName::from(Name::from_str("nixho.st.").unwrap());
        let query = LowerName::from(Name::from_str("host1.nixho.st.").unwrap());
        assert!(zone.zone_of(&query));
        assert!(!query.zone_of(&zone));
    }
}
