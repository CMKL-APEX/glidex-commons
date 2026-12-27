use super::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

/// A copy of sysfs's layout, as on one quarter of an HGX A100 board and a
/// second socket: a root port, a switch with a second switch below it, a
/// GPU and an InfiniBand NIC under the second, an NVMe drive under the
/// first; and on socket 1 a 100 GbE NIC in a bond on its own root port.
struct Sys {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sys {
    fn new() -> Sys {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        Sys { _dir: dir, root }
    }

    fn write(&self, rel: &str, text: &str) {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    fn link(&self, rel: &str, to: &str) {
        let p = self.root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        symlink(self.root.join(to), p).unwrap();
    }

    /// A PCI function at `path` (components under `devices/`).
    fn function(&self, path: &[&str], class: &str, numa: i32) {
        let rel = format!("devices/{}", path.join("/"));
        let addr = path.last().unwrap();
        self.write(&format!("{rel}/class"), class);
        self.write(&format!("{rel}/vendor"), "0x15b3");
        self.write(&format!("{rel}/device"), "0x101b");
        self.write(&format!("{rel}/numa_node"), &numa.to_string());
        self.link(&format!("bus/pci/devices/{addr}"), &rel);
    }

    fn hgx() -> Sys {
        let s = Sys::new();
        s.write("devices/system/node/online", "0-1\n");
        s.write("devices/system/node/node0/cpulist", "0-1\n");
        s.write("devices/system/node/node1/cpulist", "2-3\n");
        for (cpu, pkg) in [(0, 0), (1, 0), (2, 1), (3, 1)] {
            s.write(
                &format!("devices/system/cpu/cpu{cpu}/topology/physical_package_id"),
                &format!("{pkg}\n"),
            );
        }
        let rp = ["pci0000:00", "0000:00:01.1"];
        let up = [&rp[..], &["0000:01:00.0"]].concat();
        let down = [&up[..], &["0000:02:04.0"]].concat();
        let up2 = [&down[..], &["0000:0a:00.0"]].concat();
        let bridge = "0x060400";
        s.function(&rp, bridge, 0);
        s.function(&up, bridge, 0);
        s.function(&down, bridge, 0);
        s.function(&up2, bridge, 0);
        let d2a = [&up2[..], &["0000:0b:00.0"]].concat();
        let d2b = [&up2[..], &["0000:0b:10.0"]].concat();
        s.function(&d2a, bridge, 0);
        s.function(&d2b, bridge, 0);
        let nic = [&d2a[..], &["0000:0c:00.0"]].concat();
        s.function(&nic, "0x020700", 0);
        // The GPU sits under two more bridges of its own board.
        let g1 = [&d2b[..], &["0000:0d:00.0"]].concat();
        let g2 = [&g1[..], &["0000:0e:00.0"]].concat();
        let gpu = [&g2[..], &["0000:0f:00.0"]].concat();
        s.function(&g1, bridge, 0);
        s.function(&g2, bridge, 0);
        s.function(&gpu, "0x030200", 0);
        let d1 = [&up[..], &["0000:02:00.0"]].concat();
        let nvme = [&d1[..], &["0000:09:00.0"]].concat();
        s.function(&d1, bridge, 0);
        s.function(&nvme, "0x010802", 0);
        // Socket 1: the 100 GbE NIC on its own root port.
        let rp1 = ["pci0000:e0", "0000:e0:03.1"];
        let eth = [&rp1[..], &["0000:e1:00.0"]].concat();
        s.function(&rp1, bridge, 1);
        s.function(&eth, "0x020000", 1);
        let nic_rel = format!("devices/{}", nic.join("/"));
        let eth_rel = format!("devices/{}", eth.join("/"));
        // Netdevs: the IPoIB port, the bonded Ethernet port, the bond.
        s.link("class/net/ibp12s0/device", &nic_rel);
        s.write("class/net/ibp12s0/type", "32\n");
        s.write("class/net/ibp12s0/operstate", "up\n");
        s.write("class/net/ibp12s0/speed", "200000\n");
        s.write("class/net/ibp12s0/mtu", "2044\n");
        s.link("class/net/enp225s0f0np0/device", &eth_rel);
        s.link("class/net/enp225s0f0np0/master", "class/net/bond-apex");
        s.write("class/net/enp225s0f0np0/type", "1\n");
        s.write("class/net/enp225s0f0np0/operstate", "up\n");
        s.write("class/net/enp225s0f0np0/speed", "100000\n");
        s.write("class/net/enp225s0f0np0/mtu", "9000\n");
        s.write("class/net/bond-apex/type", "1\n");
        s.write("class/net/bmc0/type", "1\n");
        s.write("devices/usb/3-1.3:2.0/uevent", "");
        s.link("class/net/bmc0/device", "devices/usb/3-1.3:2.0");
        s.write("class/net/bmc0/speed", "-1\n");
        // RDMA devices.
        s.link("class/infiniband/mlx5_0/device", &nic_rel);
        let p = "class/infiniband/mlx5_0/ports/1";
        s.write(&format!("{p}/link_layer"), "InfiniBand\n");
        s.write(&format!("{p}/state"), "4: ACTIVE\n");
        s.write(&format!("{p}/rate"), "200 Gb/sec (4X HDR)\n");
        s.write(
            &format!("{p}/gids/0"),
            "fe80:0000:0000:0000:0c42:a103:0055:5c1e\n",
        );
        s.write(&format!("{p}/sm_lid"), "0x7\n");
        s.link("class/infiniband/mlx5_bond_0/device", &eth_rel);
        let p = "class/infiniband/mlx5_bond_0/ports/1";
        s.write(&format!("{p}/link_layer"), "Ethernet\n");
        s.write(&format!("{p}/state"), "4: ACTIVE\n");
        s.write(&format!("{p}/rate"), "100 Gb/sec (4X EDR)\n");
        s.write(&format!("{p}/gid_attrs/ndevs/0"), "bond-apex\n");
        s
    }
}

fn addr(name: &str, ip: &str, prefix: u8) -> (String, net::PortAddr) {
    (
        name.to_string(),
        net::PortAddr {
            addr: ip.parse().unwrap(),
            prefix,
        },
    )
}

#[test]
fn places_find_root_ports_and_nested_switches() {
    let s = Sys::hgx();
    let host = Host::read_in(&s.root, &[]);
    assert_eq!(host.pci.len(), 14);
    let nic = &host.places["0000:0c:00.0"];
    assert_eq!(nic.kind, pci::PciKind::Endpoint);
    assert_eq!(nic.root_port.as_deref(), Some("0000:00:01.1"));
    // The nearest switch above it is the board's second level.
    assert_eq!(nic.switch.as_deref(), Some("0000:0a:00.0"));
    assert_eq!(
        host.places["0000:01:00.0"].kind,
        pci::PciKind::SwitchUpstream
    );
    assert_eq!(
        host.places["0000:02:04.0"].kind,
        pci::PciKind::SwitchDownstream
    );
    assert_eq!(host.places["0000:e1:00.0"].switch, None);
}

#[test]
fn closeness_meets_at_any_switch_level() {
    let s = Sys::hgx();
    let host = Host::read_in(&s.root, &[]);
    // GPU and NIC: their nearest switches differ, but they meet below the
    // root port.
    assert_eq!(
        host.closeness("0000:0f:00.0", "0000:0c:00.0"),
        Closeness::Switch
    );
    // The NVMe drive shares only the top switch with the NIC.
    assert_eq!(
        host.closeness("0000:09:00.0", "0000:0c:00.0"),
        Closeness::Switch
    );
    // Across sockets.
    assert_eq!(
        host.closeness("0000:09:00.0", "0000:e1:00.0"),
        Closeness::Far
    );
    assert!(Closeness::Switch < Closeness::Numa && Closeness::Socket < Closeness::Far);
}

/// Each device's switches, nearest first: the GPU and the NIC share two,
/// the NVMe drive only the top one (spec/22-host-topology.md H29).
#[test]
fn places_list_every_switch_above_nearest_first() {
    let s = Sys::hgx();
    let host = Host::read_in(&s.root, &[]);
    let sw = |a: &str| host.places[a].switches.clone();
    assert_eq!(
        sw("0000:0f:00.0"),
        ["0000:0d:00.0", "0000:0a:00.0", "0000:01:00.0"]
    );
    assert_eq!(sw("0000:0c:00.0"), ["0000:0a:00.0", "0000:01:00.0"]);
    assert_eq!(sw("0000:09:00.0"), ["0000:01:00.0"]);
    assert_eq!(
        host.places["0000:0f:00.0"].switch.as_deref(),
        Some("0000:0d:00.0")
    );
    assert!(sw("0000:e1:00.0").is_empty());
}

#[test]
fn closeness_by_numa_node_and_socket() {
    let s = Sys::new();
    s.write("devices/system/node/online", "0-2\n");
    for (n, cpu) in [(0, 0), (1, 1), (2, 2)] {
        s.write(
            &format!("devices/system/node/node{n}/cpulist"),
            &format!("{cpu}\n"),
        );
    }
    for (cpu, pkg) in [(0, 0), (1, 0), (2, 1)] {
        s.write(
            &format!("devices/system/cpu/cpu{cpu}/topology/physical_package_id"),
            &format!("{pkg}\n"),
        );
    }
    s.function(&["pci0000:00", "0000:00:01.0"], "0x010802", 0);
    s.function(&["pci0000:00", "0000:00:02.0"], "0x020000", 0);
    s.function(&["pci0000:40", "0000:40:01.0"], "0x020000", 1);
    s.function(&["pci0000:80", "0000:80:01.0"], "0x020000", 2);
    let host = Host::read_in(&s.root, &[]);
    assert_eq!(
        host.closeness("0000:00:01.0", "0000:00:02.0"),
        Closeness::Numa
    );
    assert_eq!(
        host.closeness("0000:00:01.0", "0000:40:01.0"),
        Closeness::Socket
    );
    assert_eq!(
        host.closeness("0000:00:01.0", "0000:80:01.0"),
        Closeness::Far
    );
}

#[test]
fn one_numa_node_is_all_local() {
    let s = Sys::new();
    s.write("devices/system/cpu/online", "0-3\n");
    s.function(&["pci0000:00", "0000:00:01.0"], "0x010802", -1);
    s.function(&["pci0000:00", "0000:00:02.0"], "0x020000", -1);
    let host = Host::read_in(&s.root, &[]);
    assert_eq!(host.numa.len(), 1);
    assert_eq!(host.numa[0].cpus, vec![0, 1, 2, 3]);
    assert_eq!(
        host.closeness("0000:00:01.0", "0000:00:02.0"),
        Closeness::Numa
    );
}

#[test]
fn ports_with_rdma_fabric_bond_and_addresses() {
    let s = Sys::hgx();
    let addrs = [
        addr("ibp12s0", "192.0.2.21", 24),
        addr("bond-apex", "198.51.100.21", 24),
        addr("lo", "127.0.0.1", 8),
    ];
    let host = Host::read_in(&s.root, &addrs);
    let names: Vec<&str> = host.ports.iter().map(|p| p.name.as_str()).collect();
    // Only netdevs on a PCI function: no bond, no BMC's USB device.
    assert_eq!(names, ["enp225s0f0np0", "ibp12s0"]);
    let ib = &host.ports[1];
    assert_eq!(ib.link_layer, net::LinkLayer::Infiniband);
    assert_eq!((ib.speed_mbps, ib.mtu), (Some(200_000), 2044));
    assert_eq!(ib.addresses, vec![addrs[0].1.clone()]);
    let r = ib.rdma.as_ref().unwrap();
    assert_eq!(
        (r.device.as_str(), r.port, r.rate_gbps),
        ("mlx5_0", 1, Some(200))
    );
    assert_eq!(r.state, "ACTIVE");
    assert_eq!(r.subnet_prefix.as_deref(), Some("fe80:0000:0000:0000"));
    assert_eq!(r.sm_lid, Some(7));
    // A bond's member: its master, the bond's address and RDMA device.
    let eth = &host.ports[0];
    assert_eq!(eth.master.as_deref(), Some("bond-apex"));
    assert_eq!(eth.addresses, vec![addrs[1].1.clone()]);
    let r = eth.rdma.as_ref().unwrap();
    assert_eq!(
        (r.device.as_str(), r.link_layer),
        ("mlx5_bond_0", net::LinkLayer::Ethernet)
    );
    assert_eq!(r.subnet_prefix, None);
}

#[test]
fn a_port_has_the_addresses_of_every_master_up_its_chain() {
    // Port → bond → bridge, the address on the bridge (#425).
    let s = Sys::hgx();
    s.link("class/net/bond-apex/master", "class/net/br-apex");
    s.write("class/net/br-apex/type", "1\n");
    let addrs = [
        addr("br-apex", "192.0.2.10", 24),
        addr("ibp12s0", "198.51.100.21", 24),
    ];
    let host = Host::read_in(&s.root, &addrs);
    let eth = &host.ports[0];
    assert_eq!(eth.name, "enp225s0f0np0");
    assert_eq!(
        eth.master.as_deref(),
        Some("bond-apex"),
        "the direct master"
    );
    assert_eq!(eth.addresses, vec![addrs[0].1.clone()]);
    assert_eq!(host.ports[1].addresses, vec![addrs[1].1.clone()]);

    // A master loop ends the chain instead of hanging.
    s.link("class/net/br-apex/master", "class/net/bond-apex");
    let host = Host::read_in(&s.root, &addrs);
    assert_eq!(host.ports[0].addresses, vec![addrs[0].1.clone()]);
}

/// A GID entry under the bond's RDMA port: `gid` as sysfs writes it.
fn gid_entry(s: &Sys, index: u32, gid: &str, kind: &str, ndev: &str) {
    let p = "class/infiniband/mlx5_bond_0/ports/1";
    s.write(&format!("{p}/gids/{index}"), &format!("{gid}\n"));
    s.write(
        &format!("{p}/gid_attrs/types/{index}"),
        &format!("{kind}\n"),
    );
    s.write(
        &format!("{p}/gid_attrs/ndevs/{index}"),
        &format!("{ndev}\n"),
    );
}

#[test]
fn roce_gids_and_macs() {
    // #975's layout: the bond under a Linux bridge that is an OVS port, the
    // host address moved to OVS's internal interface, and a VLAN on the
    // bond. GIDs are on the bond, the bridge and the VLAN, none on OVS's
    // internal interface.
    let s = Sys::hgx();
    s.write("class/net/enp225s0f0np0/address", "02:00:00:AA:00:01\n");
    s.write("class/net/bond-apex/address", "02:00:00:AA:00:01\n");
    s.link("class/net/bond-apex/master", "class/net/br-apex");
    s.write("class/net/br-apex/address", "02:00:00:aa:00:01\n");
    s.link("class/net/br-apex/master", "class/net/ovs-system");
    s.write("class/net/bond-apex.30/address", "02:00:00:aa:00:01\n");
    s.write(
        "class/net/ibp12s0/address",
        "00:00:10:87:fe:80:00:00:00:00:00:00:0c:42:a1:03:00:55:5c:1e\n",
    );
    let v4 = |a: &str| format!("0000:0000:0000:0000:0000:ffff:{a}");
    let zero = "0000:0000:0000:0000:0000:0000:0000:0000";
    let ll = "fe80:0000:0000:0000:0000:00ff:fe00:0001";
    gid_entry(&s, 0, ll, "IB/RoCE v1", "bond-apex");
    gid_entry(&s, 1, ll, "RoCE v2", "bond-apex");
    // Holes: the kernel answers EINVAL for an empty entry's attributes.
    s.write(
        "class/infiniband/mlx5_bond_0/ports/1/gids/2",
        &format!("{zero}\n"),
    );
    gid_entry(&s, 4, &v4("c000:020a"), "IB/RoCE v1", "br-apex");
    gid_entry(&s, 5, &v4("c000:020a"), "RoCE v2", "br-apex");
    gid_entry(&s, 9, &v4("c633:641e"), "RoCE v2", "bond-apex.30");
    // An entry whose type can't be read is skipped.
    s.write(
        "class/infiniband/mlx5_bond_0/ports/1/gids/12",
        &format!("{}\n", v4("c633:641f")),
    );
    // A type this crate doesn't know is skipped too.
    gid_entry(&s, 13, &v4("c633:6420"), "IB", "bond-apex");
    let host = Host::read_in(&s.root, &[addr("ovsbr-apex", "192.0.2.10", 24)]);

    let eth = &host.ports[0];
    assert_eq!(eth.mac.as_deref(), Some("02:00:00:aa:00:01"), "lower case");
    assert!(
        eth.addresses.is_empty(),
        "the OVS address isn't on the chain"
    );
    let gids = &eth.rdma.as_ref().unwrap().gids;
    let got: Vec<_> = gids
        .iter()
        .map(|g| (g.index, g.gid.to_string(), g.kind, g.ndev.as_str()))
        .collect();
    use net::GidKind::{RoceV1, RoceV2};
    assert_eq!(
        got,
        [
            (0, "fe80::ff:fe00:1".to_string(), RoceV1, "bond-apex"),
            (1, "fe80::ff:fe00:1".to_string(), RoceV2, "bond-apex"),
            (4, "192.0.2.10".to_string(), RoceV1, "br-apex"),
            (5, "192.0.2.10".to_string(), RoceV2, "br-apex"),
            (9, "198.51.100.30".to_string(), RoceV2, "bond-apex.30"),
        ]
    );
    let br = &gids[3];
    assert_eq!(br.ndev_mac.as_deref(), Some("02:00:00:aa:00:01"));
    assert_eq!(br.ndev_master.as_deref(), Some("ovs-system"));
    assert_eq!(gids[0].ndev_master.as_deref(), Some("br-apex"));
    assert_eq!(gids[4].ndev_master, None, "the VLAN has no master");
    assert!(gids[0].gid.is_ipv6() && gids[4].gid.is_ipv4());

    // InfiniBand: the hardware address, and no GID table (gids/0 is the
    // fabric's, read as the subnet prefix).
    let ib = &host.ports[1];
    assert!(ib.mac.as_deref().unwrap().starts_with("00:00:10:87:fe:80"));
    let r = ib.rdma.as_ref().unwrap();
    assert!(r.gids.is_empty());
    assert_eq!(r.subnet_prefix.as_deref(), Some("fe80:0000:0000:0000"));

    // JSON round trip, with the new fields.
    let json = serde_json::to_string(&host.ports).unwrap();
    let back: Vec<net::NetPort> = serde_json::from_str(&json).unwrap();
    assert_eq!(back, host.ports);
    assert!(json.contains(r#""kind":"roce_v2""#), "{json}");
}

#[test]
fn json_from_0_3_0_still_reads() {
    // A port as 0.3.0 wrote it: no `mac`, no `gids`.
    let old = r#"{"name":"enp225s0f0np0","pci":"0000:e1:00.0",
        "link_layer":"ethernet","state":"up","speed_mbps":100000,"mtu":9000,
        "master":"bond-apex","rdma":{"device":"mlx5_bond_0","port":1,
        "link_layer":"ethernet","state":"ACTIVE","rate_gbps":100},
        "addresses":[{"addr":"198.51.100.21","prefix":24}]}"#;
    let p: net::NetPort = serde_json::from_str(old).unwrap();
    assert_eq!(p.mac, None);
    assert!(p.rdma.as_ref().unwrap().gids.is_empty());
    // And a port without them writes neither, so 0.3.0 reads it the same.
    let json = serde_json::to_string(&p).unwrap();
    assert!(!json.contains("mac") && !json.contains("gids"), "{json}");
}

#[test]
fn reads_this_host() {
    // Whatever the host has, reading it doesn't fail, and every port's PCI
    // function is in the tree.
    let host = Host::read();
    assert!(!host.numa.is_empty());
    for p in &host.ports {
        assert!(host.function(&p.pci).is_some(), "{} on {}", p.name, p.pci);
        // GIDs only on RoCE, by index, never all zeros.
        if let Some(r) = &p.rdma {
            assert!(r.link_layer == net::LinkLayer::Ethernet || r.gids.is_empty());
            assert!(r.gids.windows(2).all(|w| w[0].index < w[1].index));
            assert!(r.gids.iter().all(|g| !g.gid.is_unspecified()));
        }
    }
}

#[test]
fn cpu_lists_parse() {
    assert_eq!(
        numa::parse_list("0-3,8,10-11\n"),
        vec![0, 1, 2, 3, 8, 10, 11]
    );
    assert_eq!(numa::parse_list(""), Vec::<u32>::new());
}

#[test]
fn cpu_lists_format() {
    assert_eq!(numa::format_list(&[3, 0, 1, 2, 8, 10, 11]), "0-3,8,10-11");
    assert_eq!(numa::format_list(&[]), "");
    assert_eq!(
        numa::parse_list(&numa::format_list(&[5, 1, 2, 9])),
        vec![1, 2, 5, 9]
    );
}
