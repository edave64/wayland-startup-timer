use std::{thread, time::SystemTime};

pub fn start() -> (
    thread::JoinHandle<Option<u128>>,
    std::sync::mpsc::Sender<Event>,
) {
    // Placeholder for starting the Wayland processor
    println!("Starting Wayland processor...");
    let (tx, rx) = std::sync::mpsc::channel::<Event>();
    let mut to_compositor_leftover: Option<Vec<u8>> = None;
    let mut to_client_leftover: Option<Vec<u8>> = None;
    let mut start_time = SystemTime::now();

    let join_handle = thread::spawn(move || {
        let mut contexts = std::collections::HashMap::<u32, Context>::new();

        while let Ok(message) = rx.recv() {
            match message.event_type {
                EventType::ProcessStarted => {
                    start_time = message.timestamp;
                }
                EventType::ToCompositor | EventType::ToClient => {
                    if !contexts.contains_key(&message.connection_id) {
                        contexts.insert(message.connection_id, Context::new());
                    }
                    let mut context = contexts.get_mut(&message.connection_id).unwrap();
                    let mut payload = message.payload;
                    let leftover = if let EventType::ToClient = message.event_type {
                        &mut to_client_leftover
                    } else {
                        &mut to_compositor_leftover
                    };
                    if let Some(leftover) = leftover {
                        #[cfg(debug_assertions)]
                        eprintln!(
                            "{}: leftover: {}",
                            get_dir_string(&message.event_type, false),
                            leftover.len()
                        );
                        // This allocates a new Vec, but I don't think this should happen often, if
                        // at all.
                        // So far wayland clients are pretty good about sending complete messages
                        payload = leftover.iter().chain(&payload).copied().collect();
                    }
                    let mut slice = payload.as_mut_slice();
                    *leftover = None;

                    while !slice.is_empty() {
                        if slice.len() < 8 {
                            *leftover = Some(slice.to_vec());
                            break;
                        }
                        let peek_size =
                            u16::from_ne_bytes(slice[6..8].try_into().unwrap()) as usize;
                        if peek_size > slice.len() {
                            *leftover = Some(slice.to_vec());
                            break;
                        }

                        let original_payload = &slice[0..peek_size];

                        let ret = if let EventType::ToClient = message.event_type {
                            parse_to_client(
                                &mut &slice[0..peek_size],
                                message.timestamp,
                                &mut context,
                            )
                        } else {
                            parse_to_compositor(
                                &mut &slice[0..peek_size],
                                message.timestamp,
                                &mut context,
                            )
                        };

                        if let Err(e) = ret {
                            eprintln!(
                                "{}: ERR unable to parse message: {:?}\nBytes: {}",
                                get_dir_string(&message.event_type, true),
                                e,
                                original_payload
                                    .iter()
                                    .map(|b| format!("{:02x}", b))
                                    .collect::<Vec<String>>()
                                    .join(" ")
                            );
                        }

                        slice = &mut slice[peek_size..];
                    }
                }
            }
        }

        // tx was disconnected, so now we aggragate our data and return it.
        let mut surfaces = contexts.values().flat_map(|ctx| ctx.surfaces.clone()).collect::<Vec<_>>();
        surfaces.sort_by(|(_, a), (_, b)| {
            (a.last_height.unwrap_or(0) * a.last_width.unwrap_or(0))
                .cmp(&(b.last_height.unwrap_or(0) * b.last_width.unwrap_or(0)))
        });

        for (id, surface) in surfaces {
            if surface.xdg_surface.is_some()
                && surface.xdg_toplevel.is_some()
                && let Some(first_commit) = surface.first_commit
            {
                return Some(
                    first_commit
                        .duration_since(start_time)
                        .unwrap()
                        .as_millis(),
                );
            }
        }
        None
    });

    (join_handle, tx)
}

fn get_dir_string(t: &EventType, error: bool) -> &'static str {
    if error {
        match t {
            EventType::ToClient => "X> clnt",
            _ => "X> comp",
        }
    } else {
        match t {
            EventType::ToClient => "-> clnt",
            _ => "-> comp",
        }
    }
}

fn parse_to_compositor(
    message: &mut &[u8],
    timestamp: SystemTime,
    context: &mut Context,
) -> Result<(), WaylandError> {
    let (obj_id, opcode, size, mut payload) = consume_wayland_message(message);

    match context.object_type_registry.get(&obj_id) {
        Some(WaylandTypes::GlobalDisplay) => {
            if opcode == 0 {
                // Sync
                let callback_id = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: GlobalDisplay(obj{:x})::Sync into obj{:x}",
                    obj_id, callback_id
                );
                context
                    .object_type_registry
                    .insert(callback_id, WaylandTypes::Callback(CallbackType::Sync));
                return Ok(());
            } else if opcode == 1 {
                // GetRegistry
                let registry_id = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: GlobalDisplay(obj{:x})::GetRegistry obj{:x}",
                    obj_id, registry_id
                );
                context
                    .object_type_registry
                    .insert(registry_id, WaylandTypes::Registry);
                return Ok(());
            }
        }
        Some(WaylandTypes::Registry) => {
            if opcode == 0 {
                // Bind

                // TODO: I think we need to save this somewhere, but it hasn't come up yet.
                let _name: u32 = consume_u32(&mut payload)?;
                let interface = consume_string(&mut payload)?;
                let version = consume_u32(&mut payload)?;
                let id = consume_u32(&mut payload)?;
                let wayland_type = match interface.as_str() {
                    "wl_compositor" => Some(WaylandTypes::Compositor),
                    "xdg_wm_base" => Some(WaylandTypes::XdgWmBase),
                    "wl_shm" => Some(WaylandTypes::Shm),
                    _ => None,
                };

                if let Some(wayland_type) = wayland_type {
                    context.object_type_registry.insert(id, wayland_type);
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "-> comp: Registry(obj{:x})::Bind obj{:x}({:?}) {} v{}",
                        obj_id, id, wayland_type, interface, version
                    );
                } else {
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "-> comp: Registry(obj{:x})::Bind obj{:x} unknown interface '{}' v{}",
                        obj_id, id, interface, version
                    );
                }
                return Ok(());
            }
        }
        Some(WaylandTypes::Compositor) => {
            if opcode == 0 {
                // CreateSurface
                let surface_id: u32 = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: Compositor(obj{:x})::CreateSurface obj{:x}",
                    obj_id, surface_id
                );
                context
                    .object_type_registry
                    .insert(surface_id, WaylandTypes::Surface);
                context.surfaces.insert(
                    surface_id,
                    SurfaceInfo {
                        created_at: timestamp,
                        ..Default::default()
                    },
                );
                return Ok(());
            }
        }
        Some(WaylandTypes::XdgWmBase) => {
            if opcode == 2 {
                // get_xdg_surface
                let new_id = consume_u32(&mut payload)?;
                let surface_id = consume_u32(&mut payload)?;

                context
                    .object_type_registry
                    .insert(new_id, WaylandTypes::XdgSurface);
                context.xdg_surfaces.insert(new_id, surface_id);

                let surface = context.surfaces.get_mut(&surface_id);
                let Some(surface) = surface else {
                    eprintln!(
                        "X> comp: XdgWmBase(obj{:x})::get_xdg_surface: surface obj{:x} not found",
                        obj_id, surface_id
                    );
                    return Err(WaylandError::UnknownParameterObject(surface_id));
                };
                surface.xdg_surface = Some(new_id);

                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: XdgWmBase(obj{:x}) make XDG_Surface obj{:x} for obj{:x}",
                    obj_id, new_id, surface_id
                );
                return Ok(());
            }
        }
        Some(WaylandTypes::XdgSurface) => {
            if opcode == 1 {
                // top-level
                let toplevel_id = consume_u32(&mut payload)?;
                let surface_id = context.xdg_surfaces.get(&obj_id).unwrap();
                let surface = context.surfaces.get_mut(surface_id);
                let Some(surface) = surface else {
                    eprintln!(
                        "X> comp: XdgSurface::TopLevel surface {} not found",
                        surface_id
                    );
                    return Err(WaylandError::UnknownParameterObject(*surface_id));
                };

                surface.xdg_toplevel = Some(toplevel_id);
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: XdgSurface(obj{:x})::TopLevel obj{:x}",
                    obj_id, surface_id
                );
            }
            if opcode == 3 {
                // SetWindowGeometry
                let surface_id = context.xdg_surfaces.get(&obj_id).unwrap();
                let surface = context.surfaces.get_mut(surface_id);
                let Some(surface) = surface else {
                    eprintln!(
                        "X> comp: XdgSurface(obj{:x})::SetWindowGeometry: surface obj{:x} not found",
                        obj_id, surface_id
                    );
                    return Err(WaylandError::UnknownParameterObject(*surface_id));
                };
                let _x = consume_u32(&mut payload)?;
                let _y = consume_u32(&mut payload)?;
                let width = consume_u32(&mut payload)?;
                let height = consume_u32(&mut payload)?;
                surface.last_width = Some(width);
                surface.last_height = Some(height);
            }
        }
        Some(WaylandTypes::Surface) => {
            if opcode == 6 {
                // Commit
                let surface = context.surfaces.get_mut(&obj_id).unwrap();
                if surface.first_commit.is_none() {
                    surface.first_commit = Some(timestamp);
                }
                #[cfg(debug_assertions)]
                eprintln!("-> comp: Surface(obj{:x})::Commit", obj_id);
                return Ok(());
            }
            if opcode == 1 {
                // Attach
                let surface = context.surfaces.get_mut(&obj_id).unwrap();
                let buffer_id = consume_u32(&mut payload)?;

                let Some(buffer) = context.buffers.get(&buffer_id) else {
                    eprintln!(
                        "X> comp: Surface(obj{:x})::Attach: buffer obj{:x} not found",
                        obj_id, buffer_id
                    );
                    return Err(WaylandError::UnknownParameterObject(buffer_id));
                };
                surface.last_width = Some(buffer.width);
                surface.last_height = Some(buffer.height);

                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: Surface(obj{:x})::Attach: buffer obj{:x}",
                    obj_id, buffer_id
                );
            }
        }
        Some(WaylandTypes::Shm) => {
            if opcode == 0 {
                // CreatePool
                let id: u32 = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!("-> comp: Shm({})::CreatePool obj{:x}", obj_id, id);
                context
                    .object_type_registry
                    .insert(id, WaylandTypes::ShmPool);
                return Ok(());
            }
        }
        Some(WaylandTypes::ShmPool) => {
            if opcode == 0 {
                // CreateBuffer
                let id: u32 = consume_u32(&mut payload)?;
                let _offset = consume_u32(&mut payload)?;
                let width = consume_u32(&mut payload)?;
                let height = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: ShmPool(obj{:x})::CreateBuffer obj{:x}",
                    obj_id, id
                );
                context
                    .object_type_registry
                    .insert(id, WaylandTypes::Buffer);
                context.buffers.insert(id, BufferInfo { height, width });
                return Ok(());
            }
        }
        _ => {}
    }
    #[cfg(debug_assertions)]
    eprintln!(
        "-> comp: obj{:x} ({:?}) opc{} size{}: {}",
        obj_id,
        context.object_type_registry.get(&obj_id),
        opcode,
        size,
        payload
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<Vec<String>>()
            .join(" ")
    );
    Ok(())
}

fn parse_to_client(
    message: &mut &[u8],
    timestamp: SystemTime,
    context: &mut Context,
) -> Result<(), WaylandError> {
    let (obj_id, opcode, size, mut payload) = consume_wayland_message(&mut *message);
    match context.object_type_registry.get(&obj_id) {
        Some(WaylandTypes::Registry) => {
            if opcode == 0 {
                // Global
                let id: u32 = consume_u32(&mut payload)?;
                let interface = consume_string(&mut payload)?;
                let version = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> clnt: Registry(obj{:x})>>global {} {} v{}",
                    obj_id, id, interface, version
                );
                return Ok(());
            } else if opcode == 1 {
                // GlobalRemove
                let id: u32 = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!("-> clnt: Registry(obj{:x})>>GlobalRemove {}", obj_id, id);
                context.object_type_registry.remove(&id);
                return Ok(());
            }
        }
        Some(WaylandTypes::GlobalDisplay) => {
            if opcode == 1 {
                // DeleteId
                let id: u32 = consume_u32(&mut payload)?;
                #[cfg(debug_assertions)]
                eprintln!("-> clnt: GlobalDisplay(obj{:x})>>DeleteId {}", obj_id, id);
                context.object_type_registry.remove(&id);
                return Ok(());
            }
        }
        Some(WaylandTypes::Surface) => {
            if opcode == 0 {
                // Enter
                let surface = context.surfaces.get_mut(&obj_id).unwrap();
                if surface.first_entered.is_none() {
                    surface.first_entered = Some(timestamp);
                    #[cfg(debug_assertions)]
                    eprintln!(
                        "-> clnt: Surface(obj{:x})>>Enter for the first time at {:?}",
                        obj_id, timestamp
                    );
                }
            }
        }
        _ => {}
    }
    #[cfg(debug_assertions)]
    eprintln!(
        "-> clnt: obj{:x} ({:?}) opc{} size{}: {}",
        obj_id,
        context.object_type_registry.get(&obj_id),
        opcode,
        size,
        payload
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect::<Vec<String>>()
            .join(" ")
    );
    Ok(())
}

fn consume_u32(payload: &mut &[u8]) -> Result<u32, WaylandError> {
    if payload.len() < 4 {
        return Err(WaylandError::MalformedMessage);
    }
    if let Ok(ary) = payload[0..4].try_into() {
        let value = u32::from_ne_bytes(ary);
        *payload = &payload[4..];
        return Ok(value);
    }
    Err(WaylandError::MalformedMessage)
}

fn consume_string(payload: &mut &[u8]) -> Result<String, WaylandError> {
    let string_len = consume_u32(payload)? as usize;
    let string_len_padded = string_len.div_ceil(4) * 4;
    if payload.len() < string_len_padded {
        return Err(WaylandError::MalformedMessage);
    }
    let str_slice = &payload[0..(string_len - 1)];
    *payload = &payload[string_len_padded..];
    Ok(String::from_utf8_lossy(str_slice).into_owned())
}

fn consume_wayland_message<'a>(payload: &mut &'a [u8]) -> (u32, u16, usize, &'a [u8]) {
    // Not pretty, but the main loop should have ensured the message is long enough
    let obj_id = u32::from_ne_bytes(payload[0..4].try_into().unwrap());
    let opcode = u16::from_ne_bytes(payload[4..6].try_into().unwrap());
    let size = u16::from_ne_bytes(payload[6..8].try_into().unwrap()) as usize;
    let message_size = size - 8;
    let message_bytes = &payload[8..(8 + message_size)];
    *payload = &payload[size..];
    (obj_id, opcode, size, message_bytes)
}

struct Context {
    object_type_registry: std::collections::HashMap<u32, WaylandTypes>,
    surfaces: std::collections::HashMap<u32, SurfaceInfo>,
    xdg_surfaces: std::collections::HashMap<u32, u32>,
    buffers: std::collections::HashMap<u32, BufferInfo>,
}

impl Context {
    fn new() -> Self {
        let mut ret = Self {
            object_type_registry: std::collections::HashMap::<u32, WaylandTypes>::new(),
            surfaces: std::collections::HashMap::<u32, SurfaceInfo>::new(),
            xdg_surfaces: std::collections::HashMap::<u32, u32>::new(),
            buffers: std::collections::HashMap::<u32, BufferInfo>::new(),
        };

        ret.object_type_registry
            .insert(1, WaylandTypes::GlobalDisplay);

        ret
    }
}

#[derive(Copy, Clone, Debug)]
enum WaylandTypes {
    GlobalDisplay,
    Registry,
    Compositor,
    Surface,
    XdgWmBase,
    XdgSurface,
    Shm,
    ShmPool,
    Buffer,
    Callback(CallbackType),
}

#[derive(Copy, Clone, Debug)]
enum CallbackType {
    Sync,
}

#[derive(Clone)]
struct SurfaceInfo {
    created_at: SystemTime,
    xdg_surface: Option<u32>,
    xdg_toplevel: Option<u32>,
    last_width: Option<u32>,
    last_height: Option<u32>,
    first_entered: Option<SystemTime>,
    first_commit: Option<SystemTime>,
}

impl Default for SurfaceInfo {
    fn default() -> Self {
        Self {
            created_at: SystemTime::now(),
            xdg_surface: None,
            xdg_toplevel: None,
            last_width: None,
            last_height: None,
            first_entered: None,
            first_commit: None,
        }
    }
}

struct BufferInfo {
    height: u32,
    width: u32,
}

#[derive(Debug)]
pub enum WaylandError {
    // Field is actually used for debug output, but shows up as dead code
    UnknownParameterObject(u32),
    MalformedMessage,
}

pub enum EventType {
    ToCompositor,
    ToClient,
    ProcessStarted,
}

pub struct Event {
    connection_id: u32,
    event_type: EventType,
    timestamp: SystemTime,
    payload: Vec<u8>,
}

impl Event {
    pub fn new(connection_id: u32, event_type: EventType, timestamp: SystemTime, payload: Vec<u8>) -> Self {
        Self {
            connection_id,
            event_type,
            timestamp,
            payload,
        }
    }
}
