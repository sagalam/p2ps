use crate::{
    receiver::{receiver, ReceiverError},
    sender::{self, sender},
    socket::Sockets,
    updater::updater,
    Discoverer,
};
use acto::{AcTokioRuntime, ActoCell, ActoInput, ActoRef};
use hickory_proto::rr::Name;
use std::{
    collections::HashMap,
    mem::replace,
    net::{IpAddr, Ipv4Addr},
};

pub enum Input {
    RemoveAll,
    RemovePort(u16),
    RemoveAddr(IpAddr),
    AddAddr(u16, Vec<IpAddr>),
    SetTxt(String, Option<String>),
    RemoveTxt(String),
    AddInterface(IpAddr),
    RemoveInterface(IpAddr),
}

pub async fn guardian(
    mut ctx: ActoCell<Input, AcTokioRuntime, Result<(), ReceiverError>>,
    mut discoverer: Discoverer,
    sockets: Sockets,
    service_name: Name,
) {
    let callback = replace(&mut discoverer.callback, Box::new(|_, _| {}));
    let tau = discoverer.tau;
    let phi = discoverer.phi;
    let upd_ref = ctx.supervise(
        ctx.spawn("updater", move |ctx| updater(ctx, tau, phi, callback))
            .map_handle(Ok),
    );

    let sockets2 = sockets.clone();
    let heard = sockets.heard();
    let sn = service_name.clone();
    let snd_ref = ctx.supervise(
        ctx.spawn("sender", move |ctx| {
            sender(ctx, sockets, upd_ref, discoverer, sn)
        })
        .map_handle(Ok),
    );

    // (P2PS) A receiver ends when its last reference is dropped, so keep these for as long as the guardian runs.
    let _receiver_v4 = sockets2.v4().map(|v4| {
        let service_name = service_name.clone();
        let snd_ref = snd_ref.clone();
        let heard = heard.clone();
        ctx.spawn_supervised("receiver_v4", move |ctx| {
            receiver(ctx, service_name, v4, snd_ref, heard)
        })
    });

    let _receiver_v6 = sockets2.v6().map(|v6| {
        let service_name = service_name.clone();
        let snd_ref = snd_ref.clone();
        let heard = heard.clone();
        ctx.spawn_supervised("receiver_v6", move |ctx| {
            receiver(ctx, service_name, v6, snd_ref, heard)
        })
    });

    // Track interface receivers so we can stop them when interfaces are removed
    let mut interface_receivers: HashMap<IpAddr, ActoRef<()>> = HashMap::new();

    // Start receivers for initial interface sockets
    for addr in sockets2.get_all_interface_addresses_v4() {
        start_interface_receiver(&mut ctx, &mut interface_receivers, &sockets2, addr, &service_name, &snd_ref);
    }

    // only stop when a supervised actor stops
    loop {
        let msg = ctx.recv().await;
        match msg {
            ActoInput::NoMoreSenders => {}
            ActoInput::Supervision { id, name, result } => {
                match result {
                    Ok(Ok(_)) => tracing::warn!("actor {:?} ({}) stopped", id, name),
                    Ok(Err(e)) => {
                        tracing::warn!("actor {:?} ({}) failed: {}", id, name, e)
                    }
                    Err(e) => {
                        tracing::warn!("actor {:?} ({}) aborted: {}", id, name, e);
                    }
                }
                // (P2PS) One receiver ending (its adapter was removed) must not stop the others.
                if name.starts_with("receiver") {
                    continue;
                }
                break;
            }
            ActoInput::Message(msg) => match &msg {
                // (P2PS) May be sent again for an interface that is already there: it then only repairs what broke.
                Input::AddInterface(addr) => {
                    if let IpAddr::V4(ipv4) = addr {
                        match sockets2.add_interface_v4(*ipv4) {
                            Err(e) => {
                                tracing::debug!("Failed to add interface {}: {}", addr, e);
                            }
                            Ok(new_socket) => {
                                if new_socket {
                                    interface_receivers.remove(addr);
                                }
                                if !interface_receivers.contains_key(addr) {
                                    start_interface_receiver(
                                        &mut ctx,
                                        &mut interface_receivers,
                                        &sockets2,
                                        *ipv4,
                                        &service_name,
                                        &snd_ref,
                                    );
                                }
                            }
                        }
                    }
                }
                Input::RemoveInterface(addr) => {
                    if let IpAddr::V4(ipv4) = addr {
                        sockets2.remove_interface_v4(*ipv4);
                        // Remove the receiver reference for this interface
                        if interface_receivers.remove(addr).is_some() {
                            tracing::info!("Removed receiver reference for interface {}", addr);
                        }
                    }
                }
                _ => {
                    snd_ref.send(sender::MdnsMsg::Update(msg));
                }
            },
        }
    }
}

/// (P2PS) Starts receiving on the socket of one interface. Dropping the stored reference ends it.
fn start_interface_receiver(
    ctx: &mut ActoCell<Input, AcTokioRuntime, Result<(), ReceiverError>>,
    receivers: &mut HashMap<IpAddr, ActoRef<()>>,
    sockets: &Sockets,
    addr: Ipv4Addr,
    service_name: &Name,
    snd_ref: &ActoRef<sender::MdnsMsg>,
) {
    let Some(socket) = sockets.get_interface_socket_v4(addr) else {
        return;
    };
    let service_name = service_name.clone();
    let snd_ref = snd_ref.clone();
    let heard = sockets.heard();
    let receiver_ref = ctx.spawn_supervised(&format!("receiver_interface_{addr}"), move |ctx| {
        receiver(ctx, service_name, socket, snd_ref, heard)
    });
    receivers.insert(IpAddr::V4(addr), receiver_ref);
    tracing::info!("Started receiver for interface {}", addr);
}
