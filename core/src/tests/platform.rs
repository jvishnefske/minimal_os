// SPDX-License-Identifier: MIT
//! Host tests of the device-tree queries ([`DeviceTree`]) and of what the
//! aarch64 machine layer reads from the tree ([`arm::describe`]), against
//! generated trees shaped like the one QEMU makes for its `virt` machine.

use crate::dev::Resource;
use crate::dev::arm::{self, Gic, Platform, Uart};
use crate::dev::platform::{self as plat, DeviceTree};
use crate::fdt::build::{Node, blob};
use crate::hal::IrqSpec;

type N = Node<'static>;
type Props = Vec<(&'static str, Vec<u8>)>;

/// The phandle QEMU gives the GIC.
const GIC: u32 = 0x8002;
/// The phandle of the second interrupt controller some tests add.
const GPIO: u32 = 0x9000;
const UART: &str = "/pl011@9000000";
const UART2: &str = "/pl011@9040000";
const NO_GIC: &str = "no GICv2 interrupt controller in the device tree";
const NO_TIMER: &str = "no virtual timer interrupt in the device tree";
const NO_PARENT: &str = "interrupts without a usable interrupt parent";
const MISMATCH: &str = "interrupts does not match #interrupt-cells";

fn be(cells: &[u32]) -> Vec<u8> {
    cells.iter().flat_map(|c| c.to_be_bytes()).collect()
}

/// The value of a string-list property.
fn strs(list: &[&str]) -> Vec<u8> {
    list.iter().flat_map(|s| s.bytes().chain([0])).collect()
}

fn node(name: &'static str, props: Props, children: Vec<N>) -> N {
    Node { name, props, children }
}

fn leaf(name: &'static str, props: Props) -> N {
    node(name, props, Vec::new())
}

/// The child of `n` called `name`.
fn child<'t>(n: &'t mut N, name: &str) -> &'t mut N {
    n.children.iter_mut().find(|c| c.name == name).unwrap()
}

fn unset(n: &mut N, prop: &str) {
    n.props.retain(|(p, _)| *p != prop);
}

fn set(n: &mut N, prop: &'static str, value: Vec<u8>) {
    unset(n, prop);
    n.props.push((prop, value));
}

fn remove(n: &mut N, name: &str) {
    n.children.retain(|c| c.name != name);
}

/// An interrupt specifier addressed to the controller with `parent`.
fn spec(cells: &[u32], parent: u32) -> IrqSpec {
    IrqSpec::new(cells).unwrap().with_parent(parent)
}

/// The device tree of QEMU's aarch64 `virt` machine (as its `dumpdtb`
/// option writes it), without the nodes nothing here reads.
fn virt() -> N {
    let primecell = |name, compat, base: u32, irq: u32| {
        leaf(name, vec![("interrupts", be(&[0, irq, 4])), ("reg", be(&[0, base, 0, 0x1000])), ("compatible", strs(&[compat, "arm,primecell"]))])
    };
    let mmio = |name, base: u32, irq: u32| {
        leaf(
            name,
            vec![("dma-coherent", Vec::new()), ("interrupts", be(&[0, irq, 1])), ("reg", be(&[0, base, 0, 0x200])), ("compatible", strs(&["virtio,mmio"]))],
        )
    };
    let mut gpio = primecell("pl061@9030000", "arm,pl061", 0x0903_0000, 7);
    gpio.props.extend([("phandle", be(&[0x8004])), ("gpio-controller", Vec::new()), ("#gpio-cells", be(&[2]))]);
    node(
        "",
        vec![("interrupt-parent", be(&[GIC])), ("#size-cells", be(&[2])), ("#address-cells", be(&[2])), ("compatible", strs(&["linux,dummy-virt"]))],
        vec![
            leaf("psci", vec![("method", strs(&["hvc"])), ("compatible", strs(&["arm,psci-1.0", "arm,psci-0.2", "arm,psci"]))]),
            leaf("memory@40000000", vec![("reg", be(&[0, 0x4000_0000, 0, 0x0800_0000])), ("device_type", strs(&["memory"]))]),
            node(
                "platform-bus@c000000",
                vec![
                    ("interrupt-parent", be(&[GIC])),
                    ("ranges", be(&[0, 0, 0x0c00_0000, 0x0200_0000])),
                    ("#address-cells", be(&[1])),
                    ("#size-cells", be(&[1])),
                    ("compatible", strs(&["qemu,platform", "simple-bus"])),
                ],
                Vec::new(),
            ),
            leaf("fw-cfg@9020000", vec![("dma-coherent", Vec::new()), ("reg", be(&[0, 0x0902_0000, 0, 0x18])), ("compatible", strs(&["qemu,fw-cfg-mmio"]))]),
            mmio("virtio_mmio@a000000", 0x0a00_0000, 16),
            mmio("virtio_mmio@a000200", 0x0a00_0200, 17),
            gpio,
            primecell("pl031@9010000", "arm,pl031", 0x0901_0000, 2),
            primecell("pl011@9000000", "arm,pl011", 0x0900_0000, 1),
            node(
                "intc@8000000",
                vec![
                    ("phandle", be(&[GIC])),
                    ("reg", be(&[0, 0x0800_0000, 0, 0x1_0000, 0, 0x0801_0000, 0, 0x1_0000])),
                    ("compatible", strs(&["arm,cortex-a15-gic"])),
                    ("ranges", Vec::new()),
                    ("#size-cells", be(&[2])),
                    ("#address-cells", be(&[2])),
                    ("interrupt-controller", Vec::new()),
                    ("#interrupt-cells", be(&[3])),
                ],
                vec![leaf(
                    "v2m@8020000",
                    vec![
                        ("phandle", be(&[0x8003])),
                        ("reg", be(&[0, 0x0802_0000, 0, 0x1000])),
                        ("msi-controller", Vec::new()),
                        ("compatible", strs(&["arm,gic-v2m-frame"])),
                    ],
                )],
            ),
            node(
                "cpus",
                vec![("#size-cells", be(&[0])), ("#address-cells", be(&[1]))],
                vec![leaf("cpu@0", vec![("reg", be(&[0])), ("compatible", strs(&["arm,cortex-a57"])), ("device_type", strs(&["cpu"]))])],
            ),
            leaf(
                "timer",
                vec![
                    ("interrupts", be(&[1, 13, 0x104, 1, 14, 0x104, 1, 11, 0x104, 1, 10, 0x104])),
                    ("always-on", Vec::new()),
                    ("compatible", strs(&["arm,armv8-timer", "arm,armv7-timer"])),
                ],
            ),
            leaf("apb-pclk", vec![("phandle", be(&[0x8000])), ("clock-frequency", be(&[24_000_000])), ("compatible", strs(&["fixed-clock"]))]),
            leaf("aliases", vec![("serial0", strs(&[UART]))]),
            leaf("chosen", vec![("stdout-path", strs(&[UART])), ("bootargs", strs(&["init=/bin/init"]))]),
        ],
    )
}

/// A second UART, as `virt` has with `-machine secure=on`.
fn second_uart() -> N {
    leaf(
        "pl011@9040000",
        vec![("interrupts", be(&[0, 8, 4])), ("reg", be(&[0, 0x0904_0000, 0, 0x1000])), ("compatible", strs(&["arm,pl011", "arm,primecell"]))],
    )
}

/// An interrupt controller that is not the GIC: two cells per interrupt.
fn gpio_irq() -> N {
    leaf(
        "gpio@9050000",
        vec![
            ("phandle", be(&[GPIO])),
            ("#interrupt-cells", be(&[2])),
            ("interrupt-controller", Vec::new()),
            ("compatible", strs(&["test,gpio-irq"])),
            ("reg", be(&[0, 0x0905_0000, 0, 0x1000])),
        ],
    )
}

fn gic() -> Gic {
    Gic { path: "/intc@8000000".into(), phandle: GIC, dist: (0x0800_0000, 0x1_0000), cpu: (0x0801_0000, 0x1_0000) }
}

fn uart() -> Uart {
    Uart { path: UART.into(), regs: (0x0900_0000, 0x1000), irq: Some(spec(&[0, 1, 4], GIC)) }
}

fn uart2() -> Uart {
    Uart { path: UART2.into(), regs: (0x0904_0000, 0x1000), irq: Some(spec(&[0, 8, 4], GIC)) }
}

/// What [`arm::describe`] finds in [`virt`].
fn expected() -> Platform {
    Platform { gic: gic(), timer: spec(&[1, 11, 0x104], GIC), console: Some(uart()), rtc: Some((0x0901_0000, 0x1000)) }
}

/// [`virt`] after `change`, as a blob.
fn virt_with(change: impl FnOnce(&mut N)) -> Vec<u8> {
    let mut root = virt();
    change(&mut root);
    blob(&root)
}

/// [`arm::describe`] of [`virt`] after `change`.
fn describe(change: impl FnOnce(&mut N)) -> Result<Platform, &'static str> {
    let dtb = virt_with(change);
    arm::describe(&DeviceTree::parse(&dtb).unwrap())
}

#[test]
fn the_virt_machine_is_described() {
    assert_eq!(describe(|_| {}), Ok(expected()));
    // the other GICv2 string, and a timer that only claims the older binding
    let p = describe(|t| {
        set(child(t, "intc@8000000"), "compatible", strs(&["arm,gic-400"]));
        set(child(t, "timer"), "compatible", strs(&["arm,armv7-timer"]));
    });
    assert_eq!(p, Ok(expected()));
}

/// `stdout_path()` of [`virt`] with this `stdout-path` value.
fn stdout(value: &[u8]) -> Option<String> {
    let dtb = virt_with(|t| set(child(t, "chosen"), "stdout-path", value.to_vec()));
    DeviceTree::parse(&dtb).unwrap().stdout_path().map(String::from)
}

#[test]
fn stdout_path_is_a_path_or_an_alias_with_optional_options() {
    let uart = Some(UART.to_string());
    assert_eq!(stdout(b"/pl011@9000000\0"), uart);
    assert_eq!(stdout(b"/pl011@9000000:115200n8\0"), uart);
    assert_eq!(stdout(b"serial0\0"), uart);
    assert_eq!(stdout(b"serial0:115200\0"), uart);
    // a value without its terminator is still read
    assert_eq!(stdout(b"serial0"), uart);
    // a dangling alias, a path that is not in the tree, nonsense
    assert_eq!(stdout(b"serial1\0"), None);
    assert_eq!(stdout(b"/pl011@9999999\0"), None);
    assert_eq!(stdout(b"\0"), None);
    assert_eq!(stdout(b""), None);
    assert_eq!(stdout(b":115200\0"), None);
    assert_eq!(stdout(&[0xff, 0xfe, 0]), None);
    // an alias whose value is not a node, is not text, or is itself an alias
    for value in [&b"/nowhere\0"[..], &[0xff, 0], b"serial0\0"] {
        let dtb = virt_with(|t| {
            set(child(t, "aliases"), "serial0", value.to_vec());
            set(child(t, "chosen"), "stdout-path", strs(&["serial0"]));
        });
        assert_eq!(DeviceTree::parse(&dtb).unwrap().stdout_path(), None, "{value:?}");
    }
    // the alias is found among others; of two with one name the first is used
    let dtb = virt_with(|t| {
        let aliases = child(t, "aliases");
        aliases.props.push(("serial1", strs(&["/pl031@9010000"])));
        aliases.props.push(("serial1", strs(&["/timer"])));
        set(child(t, "chosen"), "stdout-path", strs(&["serial1:9600"]));
    });
    assert_eq!(DeviceTree::parse(&dtb).unwrap().stdout_path(), Some("/pl031@9010000"));
    // no /aliases, no stdout-path, no /chosen
    let dtb = virt_with(|t| {
        remove(t, "aliases");
        set(child(t, "chosen"), "stdout-path", strs(&["serial0"]));
    });
    assert_eq!(DeviceTree::parse(&dtb).unwrap().stdout_path(), None);
    let dtb = virt_with(|t| unset(child(t, "chosen"), "stdout-path"));
    assert_eq!(DeviceTree::parse(&dtb).unwrap().stdout_path(), None);
    let dtb = virt_with(|t| remove(t, "chosen"));
    assert_eq!(DeviceTree::parse(&dtb).unwrap().stdout_path(), None);
    // a stdout-path elsewhere than in /chosen means nothing
    let dtb = virt_with(|t| {
        unset(child(t, "chosen"), "stdout-path");
        set(child(t, "aliases"), "stdout-path", strs(&[UART]));
        set(t, "stdout-path", strs(&[UART]));
    });
    assert_eq!(DeviceTree::parse(&dtb).unwrap().stdout_path(), None);
}

#[test]
fn the_console_is_the_stdout_node_or_the_first_enabled_pl011() {
    let console = |change: &dyn Fn(&mut N)| {
        describe(|t| {
            t.children.push(second_uart());
            change(t);
        })
        .unwrap()
        .console
    };
    let stdout_is = |t: &mut N, path: &str| set(child(t, "chosen"), "stdout-path", strs(&[path]));
    let disable = |t: &mut N, name: &str| set(child(t, name), "status", strs(&["disabled"]));
    // stdout-path decides, wherever the node is
    assert_eq!(console(&|t| stdout_is(t, UART2)), Some(uart2()));
    assert_eq!(console(&|t| stdout_is(t, "/pl011@9040000:115200n8")), Some(uart2()));
    // absent, dangling or naming something that is not a PL011: the first one
    assert_eq!(console(&|t| unset(child(t, "chosen"), "stdout-path")), Some(uart()));
    assert_eq!(console(&|t| remove(t, "chosen")), Some(uart()));
    assert_eq!(console(&|t| stdout_is(t, "serial7")), Some(uart()));
    assert_eq!(console(&|t| stdout_is(t, "/pl031@9010000")), Some(uart()));
    // a disabled PL011 is skipped, as stdout-path and as the first
    assert_eq!(
        console(&|t| {
            stdout_is(t, UART2);
            disable(t, "pl011@9040000");
        }),
        Some(uart())
    );
    assert_eq!(
        console(&|t| {
            unset(child(t, "chosen"), "stdout-path");
            disable(t, "pl011@9000000");
        }),
        Some(uart2())
    );
    assert_eq!(console(&|t| disable(t, "pl011@9000000")), Some(uart2()));
    // none at all: the machine has no console, which is not an error
    let none = |t: &mut N| {
        remove(t, "pl011@9000000");
        remove(t, "pl011@9040000");
    };
    assert_eq!(console(&none), None);
    // the chosen UART's registers are unusable: no console, not another UART
    assert_eq!(console(&|t| set(child(t, "pl011@9000000"), "reg", be(&[0, 0x0900_0000, 0, 0]))), None);
    assert_eq!(console(&|t| unset(child(t, "pl011@9000000"), "reg")), None);
}

#[test]
fn a_console_interrupt_must_be_addressed_to_the_gic() {
    let console = |change: &dyn Fn(&mut N)| describe(|t| change(child(t, "pl011@9000000"))).unwrap().console.unwrap();
    let polled = Uart { irq: None, ..uart() };
    assert_eq!(console(&|_| {}), uart());
    // no interrupt, or a malformed one
    assert_eq!(console(&|u| unset(u, "interrupts")), polled);
    assert_eq!(console(&|u| set(u, "interrupts", be(&[0, 1]))), polled);
    assert_eq!(console(&|u| set(u, "interrupt-parent", be(&[0x7777]))), polled);
    // the first of several is the one
    assert_eq!(console(&|u| set(u, "interrupts", be(&[0, 40, 4, 0, 41, 4]))), Uart { irq: Some(spec(&[0, 40, 4], GIC)), ..uart() });
    // an interrupt at another controller is not one the machine layer can use
    let p = describe(|t| {
        t.children.push(gpio_irq());
        let u = child(t, "pl011@9000000");
        set(u, "interrupt-parent", be(&[GPIO]));
        set(u, "interrupts", be(&[5, 1]));
    });
    assert_eq!(p, Ok(Platform { console: Some(polled), ..expected() }));
}

#[test]
fn the_real_time_clock_is_optional() {
    assert_eq!(describe(|t| remove(t, "pl031@9010000")), Ok(Platform { rtc: None, ..expected() }));
    assert_eq!(describe(|t| set(child(t, "pl031@9010000"), "status", strs(&["disabled"]))), Ok(Platform { rtc: None, ..expected() }));
    assert_eq!(describe(|t| unset(child(t, "pl031@9010000"), "reg")), Ok(Platform { rtc: None, ..expected() }));
    // the first enabled one
    let p = describe(|t| {
        set(child(t, "pl031@9010000"), "status", strs(&["disabled"]));
        t.children.push(leaf("rtc@9060000", vec![("reg", be(&[0, 0x0906_0000, 0, 0x1000])), ("compatible", strs(&["arm,pl031"]))]));
    });
    assert_eq!(p, Ok(Platform { rtc: Some((0x0906_0000, 0x1000)), ..expected() }));
}

#[test]
fn describe_refuses_a_tree_without_a_usable_gicv2() {
    let gic = |change: &dyn Fn(&mut N)| describe(|t| change(child(t, "intc@8000000")));
    assert_eq!(describe(|t| remove(t, "intc@8000000")), Err(NO_GIC));
    // a GICv3 has other registers
    assert_eq!(gic(&|g| set(g, "compatible", strs(&["arm,gic-v3"]))), Err(NO_GIC));
    assert_eq!(gic(&|g| unset(g, "compatible")), Err(NO_GIC));
    // the CPU interface is the second reg entry
    assert_eq!(gic(&|g| set(g, "reg", be(&[0, 0x0800_0000, 0, 0x1_0000]))), Err(NO_GIC));
    assert_eq!(gic(&|g| set(g, "reg", be(&[0, 0x0800_0000, 0, 0x1_0000, 0, 0x0801_0000, 0, 0]))), Err(NO_GIC));
    assert_eq!(gic(&|g| unset(g, "reg")), Err(NO_GIC));
    // nothing can address it without a phandle
    assert_eq!(gic(&|g| unset(g, "phandle")), Err(NO_GIC));
    assert_eq!(gic(&|g| set(g, "phandle", be(&[0]))), Err(NO_GIC));
    assert_eq!(gic(&|g| set(g, "status", strs(&["disabled"]))), Err(NO_GIC));
    assert_eq!(gic(&|g| unset(g, "interrupt-controller")), Err(NO_GIC));
    // the blob of an empty tree parses, and has nothing
    let empty = blob(&leaf("", Vec::new()));
    assert_eq!(arm::describe(&DeviceTree::parse(&empty).unwrap()), Err(NO_GIC));
    // a broken tree gives the GIC's phandle to an earlier node as well: the
    // timer's specifiers would be read with that node's single cell, so the
    // GIC cannot be told apart from it and is not used
    let twin = || leaf("twin", vec![("phandle", be(&[GIC])), ("interrupt-controller", Vec::new()), ("#interrupt-cells", be(&[1]))]);
    assert_eq!(describe(|t| t.children.insert(0, twin())), Err(NO_GIC));
    // a later node with the same phandle changes nothing
    assert_eq!(describe(|t| t.children.push(twin())), Ok(expected()));
}

#[test]
fn the_gic_is_the_roots_interrupt_parent_or_else_the_first_usable_one() {
    // a second GICv2 earlier in the tree: the root's interrupt parent wins
    let spare = || {
        leaf(
            "intc@7000000",
            vec![
                ("phandle", be(&[0x7000])),
                ("reg", be(&[0, 0x0700_0000, 0, 0x1000, 0, 0x0701_0000, 0, 0x2000])),
                ("compatible", strs(&["arm,gic-400"])),
                ("interrupt-controller", Vec::new()),
                ("#interrupt-cells", be(&[3])),
            ],
        )
    };
    assert_eq!(describe(|t| t.children.insert(0, spare())), Ok(expected()));
    // the root names something that is not a GIC, or nothing: the first
    // usable GIC in tree order, and the timer must be addressed to it
    let spare_gic = Gic { path: "/intc@7000000".into(), phandle: 0x7000, dist: (0x0700_0000, 0x1000), cpu: (0x0701_0000, 0x2000) };
    let fallback = |root_parent: Option<u32>| {
        describe(|t| {
            t.children.insert(0, spare());
            t.children.push(gpio_irq());
            match root_parent {
                Some(ph) => set(t, "interrupt-parent", be(&[ph])),
                None => unset(t, "interrupt-parent"),
            }
            set(child(t, "timer"), "interrupt-parent", be(&[0x7000]));
            set(child(t, "pl011@9000000"), "interrupt-parent", be(&[GIC]));
        })
    };
    // the console's interrupt goes to the GIC that was not chosen
    let found = Platform { gic: spare_gic, timer: spec(&[1, 11, 0x104], 0x7000), console: Some(Uart { irq: None, ..uart() }), rtc: expected().rtc };
    assert_eq!(fallback(Some(GPIO)), Ok(found.clone()));
    assert_eq!(fallback(Some(0x4444)), Ok(found.clone()));
    assert_eq!(fallback(None), Ok(found));
    // an unusable first GIC is passed over
    let p = describe(|t| {
        let mut broken = spare();
        unset(&mut broken, "phandle");
        t.children.insert(0, broken);
        unset(t, "interrupt-parent");
        set(child(t, "timer"), "interrupt-parent", be(&[GIC]));
    });
    // nothing but the timer names its interrupt parent in that tree
    assert_eq!(p, Ok(Platform { console: Some(Uart { irq: None, ..uart() }), ..expected() }));
}

#[test]
fn describe_refuses_a_tree_without_a_virtual_timer_interrupt_at_the_gic() {
    let timer = |change: &dyn Fn(&mut N)| describe(|t| change(child(t, "timer")));
    assert_eq!(describe(|t| remove(t, "timer")), Err(NO_TIMER));
    assert_eq!(timer(&|n| set(n, "status", strs(&["disabled"]))), Err(NO_TIMER));
    assert_eq!(timer(&|n| set(n, "compatible", strs(&["arm,sp804"]))), Err(NO_TIMER));
    // the virtual timer is the third interrupt
    assert_eq!(timer(&|n| set(n, "interrupts", be(&[1, 13, 0x104, 1, 14, 0x104]))), Err(NO_TIMER));
    assert_eq!(timer(&|n| unset(n, "interrupts")), Err(NO_TIMER));
    assert_eq!(timer(&|n| set(n, "interrupts", be(&[1, 13, 0x104, 1, 14, 0x104, 1, 11]))), Err(NO_TIMER));
    assert_eq!(timer(&|n| set(n, "interrupt-parent", be(&[0x5555]))), Err(NO_TIMER));
    // addressed to another controller, with enough interrupts there
    let p = describe(|t| {
        t.children.push(gpio_irq());
        let n = child(t, "timer");
        set(n, "interrupt-parent", be(&[GPIO]));
        set(n, "interrupts", be(&[1, 1, 2, 1, 3, 1]));
    });
    assert_eq!(p, Err(NO_TIMER));
    // only the first enabled timer node counts
    let p = describe(|t| {
        set(child(t, "timer"), "interrupts", be(&[1, 13, 0x104]));
        t.children.push(leaf("timer2", vec![("interrupts", be(&[1, 13, 4, 1, 14, 4, 1, 11, 4])), ("compatible", strs(&["arm,armv8-timer"]))]));
    });
    assert_eq!(p, Err(NO_TIMER));
    let p = describe(|t| {
        set(child(t, "timer"), "status", strs(&["disabled"]));
        t.children.push(leaf("timer2", vec![("interrupts", be(&[1, 13, 4, 1, 14, 4, 1, 11, 4])), ("compatible", strs(&["arm,armv8-timer"]))]));
    });
    assert_eq!(p, Ok(Platform { timer: spec(&[1, 11, 4], GIC), ..expected() }));
}

/// A tree with two interrupt controllers and every way of naming (or
/// failing to name) an interrupt parent.
fn interrupt_tree() -> N {
    let irq = |name, parent: Option<Vec<u8>>, interrupts: Vec<u8>| {
        let mut n = leaf(name, vec![("interrupts", interrupts)]);
        n.props.extend(parent.map(|p| ("interrupt-parent", p)));
        n
    };
    let controller = |name, phandle: u32, cells: Option<u32>| {
        let mut n = leaf(name, vec![("phandle", be(&[phandle])), ("interrupt-controller", Vec::new())]);
        n.props.extend(cells.map(|c| ("#interrupt-cells", be(&[c]))));
        n
    };
    node(
        "",
        vec![("interrupt-parent", be(&[1]))],
        vec![
            controller("intc", 1, Some(3)),
            // itself an interrupt source of the first controller
            node(
                "gpio",
                vec![("phandle", be(&[2])), ("interrupt-controller", Vec::new()), ("#interrupt-cells", be(&[2])), ("interrupts", be(&[0, 5, 4]))],
                Vec::new(),
            ),
            node(
                "soc",
                Vec::new(),
                vec![
                    irq("uart", None, be(&[0, 1, 4])),
                    node(
                        "bus",
                        vec![("interrupt-parent", be(&[2]))],
                        vec![
                            irq("button", None, be(&[3, 1, 4, 2])),
                            irq("own", Some(be(&[1])), be(&[0, 9, 4])),
                            leaf("quiet", vec![("compatible", strs(&["test,quiet"]))]),
                            irq("odd", None, be(&[3, 1, 4])),
                            irq("empty", None, Vec::new()),
                        ],
                    ),
                ],
            ),
            irq("dangling", Some(be(&[77])), be(&[0, 1, 4])),
            irq("malformed", Some(vec![0, 0, 1]), be(&[0, 1, 4])),
            irq("zero", Some(be(&[0])), be(&[0, 1, 4])),
            // a node with a phandle that is no interrupt controller
            leaf("nexus", vec![("phandle", be(&[3]))]),
            irq("via-nexus", Some(be(&[3])), be(&[0, 1, 4])),
            controller("none", 4, Some(0)),
            irq("to-none", Some(be(&[4])), be(&[0, 1, 4])),
            controller("wide", 5, Some(5)),
            irq("to-wide", Some(be(&[5])), be(&[0, 1, 2, 3, 4])),
            controller("four", 6, Some(4)),
            irq("to-four", Some(be(&[6])), be(&[9, 8, 7, 6])),
            controller("one", 7, Some(1)),
            irq("to-one", Some(be(&[7])), be(&[9, 8, 7])),
            // the reserved phandle values name no node
            controller("reserved", 0, Some(1)),
            controller("reserved2", u32::MAX, Some(1)),
            irq("to-reserved", Some(be(&[u32::MAX])), be(&[1])),
        ],
    )
}

#[test]
fn interrupt_parents_are_inherited_and_a_nodes_own_wins() {
    let dtb = blob(&interrupt_tree());
    let t = DeviceTree::parse(&dtb).unwrap();
    assert_eq!(t.interrupt_parent("/"), Some("/intc"));
    // inherited from the root, two levels up
    assert_eq!(t.interrupt_parent("/soc/uart"), Some("/intc"));
    assert_eq!(t.interrupt_parent("/soc"), Some("/intc"));
    assert_eq!(t.interrupts("/soc/uart"), Ok(vec![spec(&[0, 1, 4], 1)]));
    // the nearest ancestor's property, not the root's
    assert_eq!(t.interrupt_parent("/soc/bus"), Some("/gpio"));
    assert_eq!(t.interrupt_parent("/soc/bus/button"), Some("/gpio"));
    assert_eq!(t.interrupt_parent("/soc/bus/quiet"), Some("/gpio"));
    // the second controller's specifiers have its phandle and two cells
    let button = t.interrupts("/soc/bus/button").unwrap();
    assert_eq!(button, [spec(&[3, 1], 2), spec(&[4, 2], 2)]);
    assert_eq!((button[0].parent, button[0].as_slice()), (2, &[3, 1][..]));
    // a node's own property wins over its ancestors'
    assert_eq!(t.interrupt_parent("/soc/bus/own"), Some("/intc"));
    assert_eq!(t.interrupts("/soc/bus/own"), Ok(vec![spec(&[0, 9, 4], 1)]));
    // a controller that is itself an interrupt source
    assert_eq!(t.interrupt_parent("/gpio"), Some("/intc"));
    assert_eq!(t.interrupts("/gpio"), Ok(vec![spec(&[0, 5, 4], 1)]));
    // one to four cells
    assert_eq!(t.interrupts("/to-four"), Ok(vec![spec(&[9, 8, 7, 6], 6)]));
    assert_eq!(t.interrupts("/to-one"), Ok(vec![spec(&[9], 7), spec(&[8], 7), spec(&[7], 7)]));
    // no interrupts property: nothing, and no error
    assert_eq!(t.interrupts("/soc/bus/quiet"), Ok(Vec::new()));
    assert_eq!(t.interrupts("/intc"), Ok(Vec::new()));
    assert_eq!(t.interrupts("/nowhere"), Ok(Vec::new()));
    assert_eq!(t.interrupt_parent("/nowhere"), None);
}

#[test]
fn interrupts_without_a_usable_parent_or_of_the_wrong_length_are_errors() {
    let dtb = blob(&interrupt_tree());
    let t = DeviceTree::parse(&dtb).unwrap();
    // the phandle names no node, is malformed, or is a reserved value
    for path in ["/dangling", "/malformed", "/zero", "/to-reserved"] {
        assert_eq!(t.interrupt_parent(path), None, "{path}");
        assert_eq!(t.interrupts(path), Err(NO_PARENT), "{path}");
    }
    assert_eq!((t.phandle("/reserved"), t.phandle("/reserved2"), t.by_phandle(0), t.by_phandle(u32::MAX)), (None, None, None, None));
    // a parent that is not an interrupt controller is reported as it is;
    // without #interrupt-cells its specifiers cannot be read
    assert_eq!(t.interrupt_parent("/via-nexus"), Some("/nexus"));
    assert!(!t.is_interrupt_controller("/nexus"));
    assert_eq!(t.interrupts("/via-nexus"), Err(NO_PARENT));
    // #interrupt-cells of 0 or more than 4
    assert_eq!(t.interrupt_parent("/to-none"), Some("/none"));
    assert_eq!(t.interrupts("/to-none"), Err(NO_PARENT));
    assert_eq!(t.interrupts("/to-wide"), Err(NO_PARENT));
    // not a whole number of specifiers, or none
    assert_eq!(t.interrupts("/soc/bus/odd"), Err(MISMATCH));
    assert_eq!(t.interrupts("/soc/bus/empty"), Err(MISMATCH));
    // no interrupt-parent anywhere
    let mut root = interrupt_tree();
    unset(&mut root, "interrupt-parent");
    let dtb = blob(&root);
    let t = DeviceTree::parse(&dtb).unwrap();
    assert_eq!(t.interrupt_parent("/"), None);
    assert_eq!(t.interrupt_parent("/soc/uart"), None);
    assert_eq!(t.interrupts("/soc/uart"), Err(NO_PARENT));
    assert_eq!(t.interrupts("/soc/bus/button"), Ok(vec![spec(&[3, 1], 2), spec(&[4, 2], 2)]));
}

#[test]
fn nodes_are_listed_in_tree_order_and_found_by_compatibility() {
    let dtb = virt_with(|_| {});
    let t = DeviceTree::parse(&dtb).unwrap();
    let paths: Vec<&str> = t.paths().collect();
    assert_eq!(
        paths,
        [
            "/",
            "/psci",
            "/memory@40000000",
            "/platform-bus@c000000",
            "/fw-cfg@9020000",
            "/virtio_mmio@a000000",
            "/virtio_mmio@a000200",
            "/pl061@9030000",
            "/pl031@9010000",
            UART,
            "/intc@8000000",
            "/intc@8000000/v2m@8020000",
            "/cpus",
            "/cpus/cpu@0",
            "/timer",
            "/apb-pclk",
            "/aliases",
            "/chosen",
        ]
    );
    assert_eq!(t.compatible(UART), ["arm,pl011", "arm,primecell"]);
    assert_eq!(t.compatible("/"), ["linux,dummy-virt"]);
    assert!(t.compatible("/chosen").is_empty());
    assert!(t.compatible("/nowhere").is_empty());
    // any string of the list matches; the first node in tree order is found
    assert_eq!(t.find_compatible("arm,pl011"), Some(UART));
    assert_eq!(t.find_compatible("arm,primecell"), Some("/pl061@9030000"));
    assert_eq!(t.find_compatible("virtio,mmio"), Some("/virtio_mmio@a000000"));
    assert_eq!(t.find_compatible("arm,psci"), Some("/psci"));
    assert_eq!(t.find_compatible("arm,gic-v3"), None);
    // not a prefix or substring match
    assert_eq!(t.find_compatible("arm,pl0"), None);
    assert_eq!(t.find_compatible(""), None);
    // disabled nodes are not found; malformed lists are empty
    let dtb = virt_with(|t| {
        set(child(t, "pl061@9030000"), "status", strs(&["disabled"]));
        set(child(t, "pl031@9010000"), "status", strs(&["fail"]));
        set(child(t, "pl011@9000000"), "status", strs(&["ok"]));
        set(child(t, "virtio_mmio@a000000"), "compatible", vec![0xff, 0]);
        set(child(t, "virtio_mmio@a000200"), "status", strs(&["okay"]));
        set(child(t, "psci"), "compatible", b"arm,psci\0\0".to_vec());
        set(child(t, "timer"), "compatible", Vec::new());
    });
    let t = DeviceTree::parse(&dtb).unwrap();
    assert_eq!(t.find_compatible("arm,primecell"), Some(UART));
    assert_eq!(t.find_compatible("virtio,mmio"), Some("/virtio_mmio@a000200"));
    assert_eq!(t.find_compatible("arm,psci"), None);
    assert!(t.compatible("/virtio_mmio@a000000").is_empty());
    assert!(t.compatible("/psci").is_empty());
    assert!(t.compatible("/timer").is_empty());
    assert_eq!(t.compatible("/pl061@9030000"), ["arm,pl061", "arm,primecell"]);
    let enabled: Vec<bool> =
        ["/pl061@9030000", "/pl031@9010000", UART, "/virtio_mmio@a000200", "/chosen", "/", "/nowhere"].iter().map(|p| t.enabled(p)).collect();
    assert_eq!(enabled, [false, false, true, true, true, true, false]);
}

#[test]
fn phandles_and_interrupt_controllers_are_found() {
    let dtb = virt_with(|t| t.children.push(gpio_irq()));
    let t = DeviceTree::parse(&dtb).unwrap();
    assert_eq!(t.phandle("/intc@8000000"), Some(GIC));
    assert_eq!(t.phandle("/intc@8000000/v2m@8020000"), Some(0x8003));
    assert_eq!(t.phandle(UART), None);
    assert_eq!(t.phandle("/nowhere"), None);
    assert_eq!(t.by_phandle(GIC), Some("/intc@8000000"));
    assert_eq!(t.by_phandle(0x8003), Some("/intc@8000000/v2m@8020000"));
    assert_eq!(t.by_phandle(0x8000), Some("/apb-pclk"));
    assert_eq!(t.by_phandle(GPIO), Some("/gpio@9050000"));
    assert_eq!(t.by_phandle(0x1234), None);
    assert!(t.is_interrupt_controller("/intc@8000000"));
    assert!(t.is_interrupt_controller("/gpio@9050000"));
    // the PL061 is a GPIO controller, not an interrupt controller
    assert!(!t.is_interrupt_controller("/pl061@9030000"));
    assert!(!t.is_interrupt_controller("/intc@8000000/v2m@8020000"));
    assert!(!t.is_interrupt_controller("/nowhere"));
    assert_eq!(t.interrupt_parent("/"), Some("/intc@8000000"));
    assert_eq!(t.interrupt_parent("/platform-bus@c000000"), Some("/intc@8000000"));
    assert_eq!(t.interrupts("/virtio_mmio@a000000"), Ok(vec![spec(&[0, 16, 1], GIC)]));
    // a malformed phandle is none; of two nodes with one phandle the first is found
    let dtb = virt_with(|t| {
        set(child(t, "intc@8000000"), "phandle", vec![0x80, 0x02]);
        set(child(t, "pl011@9000000"), "phandle", be(&[0x8004]));
    });
    let t = DeviceTree::parse(&dtb).unwrap();
    assert_eq!((t.phandle("/intc@8000000"), t.by_phandle(GIC)), (None, None));
    assert_eq!(t.by_phandle(0x8004), Some("/pl061@9030000"));
}

#[test]
fn reg_gives_cpu_physical_ranges() {
    let dtb = virt_with(|t| {
        let bus = child(t, "platform-bus@c000000");
        bus.children.push(leaf("dev@1000", vec![("reg", be(&[0x1000, 0x100, 0x01ff_ff00, 0x100]))]));
        bus.children.push(leaf("past@2000000", vec![("reg", be(&[0x0200_0000, 0x100]))]));
        bus.children.push(leaf("straddles@1ffff00", vec![("reg", be(&[0x01ff_ff00, 0x101]))]));
        t.children.push(leaf("short", vec![("reg", be(&[0, 0x0b00_0000, 0]))]));
        t.children.push(leaf("none", vec![("reg", Vec::new())]));
        t.children.push(leaf("empty", vec![("reg", be(&[0, 0x0b00_0000, 0, 0]))]));
        t.children.push(leaf("wraps", vec![("reg", be(&[0xffff_ffff, 0xffff_f000, 0, 0x2000]))]));
        t.children.push(leaf("top", vec![("reg", be(&[0xffff_ffff, 0xffff_f000, 0, 0x1000]))]));
        t.children.push(leaf("second-bad", vec![("reg", be(&[0, 0x0b00_0000, 0, 0x100, 0, 0x0b00_1000, 0, 0]))]));
        t.children.push(node("opaque", vec![("#address-cells", be(&[1])), ("#size-cells", be(&[1]))], vec![leaf("hidden@0", vec![("reg", be(&[0, 0x10]))])]));
    });
    let t = DeviceTree::parse(&dtb).unwrap();
    assert_eq!(t.reg("/intc@8000000"), Some(vec![(0x0800_0000, 0x1_0000), (0x0801_0000, 0x1_0000)]));
    assert_eq!(t.reg(UART), Some(vec![(0x0900_0000, 0x1000)]));
    assert_eq!(t.reg("/memory@40000000"), Some(vec![(0x4000_0000, 0x0800_0000)]));
    // through an empty `ranges` (the same addresses) and through a mapping one
    assert_eq!(t.reg("/intc@8000000/v2m@8020000"), Some(vec![(0x0802_0000, 0x1000)]));
    assert_eq!(t.reg("/platform-bus@c000000/dev@1000"), Some(vec![(0x0c00_1000, 0x100), (0x0dff_ff00, 0x100)]));
    // outside the bus's range, wholly or partly
    assert_eq!(t.reg("/platform-bus@c000000/past@2000000"), None);
    assert_eq!(t.reg("/platform-bus@c000000/straddles@1ffff00"), None);
    // a bus without `ranges` does not map its children
    assert_eq!(t.reg("/opaque/hidden@0"), None);
    // a CPU number is not memory; the root, a bus and /chosen have no reg
    assert_eq!(t.reg("/cpus/cpu@0"), None);
    assert_eq!(t.reg("/"), None);
    assert_eq!(t.reg("/platform-bus@c000000"), None);
    assert_eq!(t.reg("/chosen"), None);
    assert_eq!(t.reg("/nowhere"), None);
    // wrong length, no entries, size 0, past the end of the address space
    assert_eq!(t.reg("/short"), None);
    assert_eq!(t.reg("/none"), None);
    assert_eq!(t.reg("/empty"), None);
    assert_eq!(t.reg("/wraps"), None);
    assert_eq!(t.reg("/top"), None);
    assert_eq!(t.reg("/second-bad"), None);
    // a root with a `reg` of its own: there is no bus to read it by
    let dtb = blob(&leaf("", vec![("reg", be(&[0, 0x1000, 0x100]))]));
    assert_eq!(DeviceTree::parse(&dtb).unwrap().reg("/"), None);
}

/// A device under two nested buses; `outer` and `inner` are the buses'
/// properties, `reg` the device's.
fn nested(root: Props, outer: Props, inner: Props, reg: &[u32]) -> Vec<u8> {
    blob(&node(
        "",
        root,
        vec![node("outer", outer, vec![node("inner", inner, vec![leaf("dev", vec![("compatible", strs(&["test,dev"])), ("reg", be(reg))])])])],
    ))
}

fn cells(address: u32, size: u32) -> Props {
    vec![("#address-cells", be(&[address])), ("#size-cells", be(&[size]))]
}

fn with_ranges(mut props: Props, ranges: &[u32]) -> Props {
    props.push(("ranges", be(ranges)));
    props
}

#[test]
fn addresses_are_translated_through_every_bus() {
    let reg = |dtb: &[u8]| DeviceTree::parse(dtb).unwrap().reg("/outer/inner/dev");
    // inner 0x100 -> outer 0x2100 -> CPU 0x8000_2100; the second range of each bus is the one that fits
    let outer = || with_ranges(cells(1, 1), &[0x9000, 0, 0x1000, 0x100, 0, 0, 0x8000_0000, 0x1_0000]);
    let inner = || with_ranges(cells(1, 1), &[0x4000, 0x7000, 0x100, 0, 0x2000, 0x1000]);
    assert_eq!(reg(&nested(cells(2, 2), outer(), inner(), &[0x100, 0x10])), Some(vec![(0x8000_2100, 0x10)]));
    // the default cell counts of the root: two address cells, one size cell
    assert_eq!(reg(&nested(Vec::new(), outer(), inner(), &[0x100, 0x10])), Some(vec![(0x8000_2100, 0x10)]));
    // ... and of a bus that does not say
    let plain = with_ranges(Vec::new(), &[0, 0, 0x5000, 0x1000]);
    assert_eq!(reg(&nested(cells(2, 2), outer(), plain, &[0, 0x20, 0x10])), Some(vec![(0x8000_5020, 0x10)]));
    // an address no range of the outer bus covers
    let far = with_ranges(cells(1, 1), &[0, 0x2_0000, 0x1000]);
    assert_eq!(reg(&nested(cells(2, 2), outer(), far, &[0x100, 0x10])), None);
    // a `ranges` that is not a whole number of entries
    let ragged = with_ranges(cells(1, 1), &[0, 0x2000]);
    assert_eq!(reg(&nested(cells(2, 2), outer(), ragged, &[0x100, 0x10])), None);
    // an outer bus without `ranges`
    assert_eq!(reg(&nested(cells(2, 2), cells(1, 1), inner(), &[0x100, 0x10])), None);
    // a range that translates past the end of the address space
    let high = with_ranges(cells(2, 2), &[0, 0, 0xffff_ffff, 0xffff_ff00, 0, 0x1000]);
    let same = || with_ranges(cells(2, 2), &[]);
    assert_eq!(reg(&nested(cells(2, 2), high, same(), &[0, 0x200, 0, 0x10])), None);
    // an address whose end wraps while a bus is asked about it
    let all = with_ranges(cells(2, 2), &[0, 0, 0, 0, 0xffff_ffff, 0xffff_ffff]);
    assert_eq!(reg(&nested(cells(2, 2), all, same(), &[0xffff_ffff, 0xffff_fff0, 0, 0x20])), None);
    // a range whose own end wraps
    let wild = with_ranges(cells(2, 2), &[0xffff_ffff, 0xffff_0000, 0, 0, 0, 0x2_0000]);
    assert_eq!(reg(&nested(cells(2, 2), wild, same(), &[0xffff_ffff, 0xffff_0000, 0, 0x20])), None);
}

#[test]
fn hostile_cell_counts_are_refused_without_arithmetic_on_them() {
    let tree = |root: Props, outer: Props, inner: Props, reg: &[u32]| {
        let dtb = nested(root, outer, inner, reg);
        let t = DeviceTree::parse(&dtb).unwrap();
        let mut warnings = Vec::new();
        let nodes = plat::discover_in(&t, &[], &mut |p, w| warnings.push(format!("{p}: {w}")));
        (t.reg("/outer/inner/dev"), nodes.len(), warnings)
    };
    let mismatch = || vec!["/outer/inner/dev: reg does not match #address-cells and #size-cells".to_string()];
    let inner = || with_ranges(cells(1, 1), &[0, 0, 0x1000]);
    let outer = || with_ranges(cells(1, 1), &[0, 0, 0, 0x1000]);
    assert_eq!(tree(cells(2, 2), outer(), inner(), &[0x100, 0x10]), (Some(vec![(0x100, 0x10)]), 1, Vec::new()));
    // the device's own bus: a count that would overflow the entry size, and counts over two
    for (a, s) in [(u32::MAX, 1), (1, u32::MAX), (0x4000_0000, 0x4000_0000), (3, 1), (1, 3)] {
        assert_eq!(tree(cells(2, 2), outer(), with_ranges(cells(a, s), &[0, 0, 0x1000]), &[0x100, 0x10]), (None, 0, mismatch()), "{a} {s}");
    }
    // a bus further up: the device is not reachable, which is not worth a warning
    for (a, s) in [(u32::MAX, 1), (1, u32::MAX), (3, 1), (1, 3)] {
        assert_eq!(tree(cells(2, 2), with_ranges(cells(a, s), &[0, 0, 0, 0x1000]), inner(), &[0x100, 0x10]), (None, 0, Vec::new()), "{a} {s}");
    }
    assert_eq!(tree(cells(u32::MAX, 2), outer(), inner(), &[0x100, 0x10]), (None, 0, Vec::new()));
    // no cells at all in a `ranges` that is not empty
    let none = with_ranges(cells(0, 0), &[0]);
    let onto_none = with_ranges(cells(1, 1), &[0, 0x1000]);
    assert_eq!(tree(cells(0, 2), none, onto_none, &[0x100, 0x10]), (None, 0, Vec::new()));
    // malformed counts (not one cell) fall back to the defaults: two and one
    let odd: Props = vec![("#address-cells", vec![1]), ("#size-cells", vec![0, 0, 0, 0, 1]), ("ranges", Vec::new())];
    assert_eq!(tree(cells(2, 2), with_ranges(cells(2, 1), &[]), odd, &[0, 0x100, 0x10]), (Some(vec![(0x100, 0x10)]), 1, Vec::new()));
}

#[test]
fn discovery_addresses_each_interrupt_to_its_parent() {
    let dtb = virt_with(|t| {
        t.children.push(gpio_irq());
        let mut button = leaf("button@b000000", vec![("compatible", strs(&["test,button"])), ("reg", be(&[0, 0x0b00_0000, 0, 0x100]))]);
        button.props.extend([("interrupt-parent", be(&[GPIO])), ("interrupts", be(&[3, 1, 4, 2]))]);
        t.children.push(button);
        let mut lost = leaf("lost@b001000", vec![("compatible", strs(&["test,lost"])), ("reg", be(&[0, 0x0b00_1000, 0, 0x100]))]);
        lost.props.extend([("interrupt-parent", be(&[0x6666])), ("interrupts", be(&[0, 1, 4]))]);
        t.children.push(lost);
        // the range of a node that is dropped for its interrupts stays free
        t.children.push(leaf("after@b001000", vec![("compatible", strs(&["test,after"])), ("reg", be(&[0, 0x0b00_1000, 0, 0x100]))]));
    });
    let ram = [(0x4000_0000, 0x4800_0000)];
    let mut warnings = Vec::new();
    let t = DeviceTree::parse(&dtb).unwrap();
    let nodes = plat::discover_in(&t, &ram, &mut |p, w| warnings.push(format!("{p}: {w}")));
    let found: Vec<(&str, Vec<IrqSpec>)> = nodes
        .iter()
        .map(|n| {
            let irqs = n.resources.iter().filter_map(|r| if let Resource::Irq(s) = r { Some(*s) } else { None }).collect();
            (n.path.as_str(), irqs)
        })
        .collect();
    assert_eq!(
        found,
        [
            ("/fw-cfg@9020000", vec![]),
            ("/virtio_mmio@a000000", vec![spec(&[0, 16, 1], GIC)]),
            ("/virtio_mmio@a000200", vec![spec(&[0, 17, 1], GIC)]),
            ("/pl061@9030000", vec![spec(&[0, 7, 4], GIC)]),
            ("/pl031@9010000", vec![spec(&[0, 2, 4], GIC)]),
            (UART, vec![spec(&[0, 1, 4], GIC)]),
            ("/intc@8000000", vec![]),
            ("/intc@8000000/v2m@8020000", vec![]),
            ("/gpio@9050000", vec![]),
            ("/button@b000000", vec![spec(&[3, 1], GPIO), spec(&[4, 2], GPIO)]),
            ("/after@b001000", vec![]),
        ]
    );
    // windows come before interrupts
    assert_eq!(nodes[5].resources, [Resource::Window(0x0900_0000, 0x1000), Resource::Irq(spec(&[0, 1, 4], GIC))]);
    assert_eq!(nodes[6].resources, [Resource::Window(0x0800_0000, 0x1_0000), Resource::Window(0x0801_0000, 0x1_0000)]);
    assert_eq!(warnings, ["/lost@b001000: interrupts without a usable interrupt parent"]);
    // the wrapper parses and does the same
    let mut again = Vec::new();
    assert_eq!(plat::discover(&dtb, &ram, &mut |p, w| again.push(format!("{p}: {w}"))), Some(nodes));
    assert_eq!(again, warnings);
}

#[test]
fn malformed_blobs_are_refused_and_bare_nodes_keep_their_place() {
    let dtb = virt_with(|_| {});
    assert!(DeviceTree::parse(b"junk").is_none());
    assert!(DeviceTree::parse(&[]).is_none());
    assert!(DeviceTree::parse(&dtb[..dtb.len() / 2]).is_none());
    let mut bad = dtb.clone();
    bad[40..44].copy_from_slice(&7u32.to_be_bytes()); // unknown token
    assert!(DeviceTree::parse(&bad).is_none());
    assert_eq!(plat::discover(&bad, &[], &mut |_, _| {}), None);
    // the walker reports properties: a node without any is known through its
    // descendants, in its place in the tree, and the root always is
    let bare = blob(&node(
        "",
        Vec::new(),
        vec![
            node("a", Vec::new(), vec![node("b", Vec::new(), vec![leaf("c", vec![("x", vec![1])])]), leaf("d", vec![("x", vec![2])])]),
            leaf("e", Vec::new()),
            leaf("f", vec![("status", strs(&["okay"]))]),
        ],
    ));
    let t = DeviceTree::parse(&bare).unwrap();
    assert_eq!(t.paths().collect::<Vec<_>>(), ["/", "/a", "/a/b", "/a/b/c", "/a/d", "/f"]);
    assert!(t.enabled("/a/b") && !t.enabled("/e"));
    assert_eq!(t.interrupt_parent("/a/b/c"), None);
    let empty = blob(&leaf("", Vec::new()));
    let t = DeviceTree::parse(&empty).unwrap();
    assert_eq!(t.paths().collect::<Vec<_>>(), ["/"]);
    assert_eq!(plat::discover_in(&t, &[], &mut |_, _| {}), []);
}

/// Every query, for its side effects only: none may panic.
fn ask_everything(t: &DeviceTree, path: &str) {
    let _ = (t.compatible(path), t.enabled(path), t.reg(path), t.phandle(path), t.is_interrupt_controller(path));
    let _ = (t.interrupt_parent(path), t.interrupts(path), t.find_compatible(path), t.stdout_path());
}

#[test]
fn text_that_is_not_a_node_path_names_nothing() {
    let dtb = virt_with(|_| {});
    let t = DeviceTree::parse(&dtb).unwrap();
    for path in ["", "x", "pl011@9000000", "a/", "//", "/pl011@9000000/", "//pl011@9000000", "/chosen/stdout-path", "/\0", "é/é"] {
        ask_everything(&t, path);
        assert_eq!((t.enabled(path), t.reg(path), t.phandle(path), t.is_interrupt_controller(path)), (false, None, None, false), "{path:?}");
        assert_eq!((t.interrupt_parent(path), t.interrupts(path), t.compatible(path)), (None, Ok(Vec::new()), Vec::new()), "{path:?}");
    }
}

/// A device with a name of any lifetime; with `irq`, one that names itself
/// (phandle 9) as an interrupt controller it is not.
fn device(name: &str, irq: bool) -> Node<'_> {
    let mut props = vec![("compatible", strs(&["test,dev"])), ("reg", be(&[0, 0x1000, 0, 0x100]))];
    if irq {
        props.extend([("interrupts", be(&[0, 1, 4])), ("phandle", be(&[9]))]);
    }
    Node { name, props, children: Vec::new() }
}

#[test]
fn node_names_with_slashes_are_walked_without_recursion_or_panic() {
    // one node whose name is as many path components as a path can hold
    let deep = "a/".repeat(126) + "a";
    let device = |name| device(name, true);
    let root: Props = vec![("#address-cells", be(&[2])), ("#size-cells", be(&[2])), ("interrupt-parent", be(&[9]))];
    for name in [deep.as_str(), "/", "a/", "//", "a//b", "/a"] {
        let dtb = blob(&Node { name, props: root.clone(), children: Vec::new() });
        assert!(DeviceTree::parse(&dtb).is_some(), "{name:?}");
        let dtb = blob(&Node { name: "", props: root.clone(), children: vec![Node { children: vec![device("x")], ..device(name) }] });
        let t = DeviceTree::parse(&dtb).unwrap();
        let paths: Vec<String> = t.paths().map(String::from).collect();
        for path in &paths {
            ask_everything(&t, path);
        }
        // the ancestors come first, each once
        assert_eq!(paths[0], "/", "{name:?}");
        assert!(paths.iter().enumerate().all(|(i, p)| !paths[..i].contains(p)), "{name:?}");
        assert_eq!(paths.last().unwrap(), &format!("/{name}/x"), "{name:?}");
        let _ = plat::discover_in(&t, &[], &mut |_, _| {});
        let _ = arm::describe(&t);
    }
    let dtb = blob(&Node { name: "", props: root.clone(), children: vec![device(&deep)] });
    assert_eq!(DeviceTree::parse(&dtb).unwrap().paths().count(), 128);
    // a node called "/" under the root is a device like any other ...
    let discover = |irq| {
        let dtb = blob(&Node { name: "", props: root.clone(), children: vec![self::device("/", irq)] });
        let mut warnings = Vec::new();
        let nodes = plat::discover(&dtb, &[], &mut |p, w| warnings.push(format!("{p}: {w}"))).unwrap();
        (nodes, warnings)
    };
    let found = plat::Node { path: "//".into(), compatible: vec!["test,dev".into()], resources: vec![Resource::Window(0x1000, 0x100)] };
    assert_eq!(discover(false), (vec![found], Vec::new()));
    // ... and one whose interrupt parent (itself) has no #interrupt-cells is not
    assert_eq!(discover(true), (Vec::new(), vec!["//: interrupts without a usable interrupt parent".to_string()]));
}
