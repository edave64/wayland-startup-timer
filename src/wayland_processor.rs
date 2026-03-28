use std::{array::TryFromSliceError, thread, time::SystemTime};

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
                            get_dir_string(&message.event_type),
                            leftover.len()
                        );
                        // This allocates a new Vec, but I don't think this should happen often, if
                        // at all.
                        // So far wayland clients are pretty good about sending complete messages
                        payload = leftover.iter().chain(&payload).copied().collect();
                    }
                    let slice = &mut &payload[..];
                    *leftover = None;

                    while !slice.is_empty() {
                        let original_slice = &slice[..];

                        let ret = if let EventType::ToClient = message.event_type {
                            parse_to_client(slice, message.timestamp, &mut context)
                        } else {
                            parse_to_compositor(slice, message.timestamp, &mut context)
                        };

                        if let Err(WaylandError::BufferTooSmall) = ret {
                            *leftover = Some(slice.to_vec());
                        } else if let Err(e) = ret {
                            eprintln!(
                                "{}: ERR unable to parse message: {:?}\nBytes: {}",
                                get_dir_error_string(&message.event_type),
                                e,
                                original_slice[0..(original_slice.len() - slice.len())]
                                    .iter()
                                    .map(|b| format!("{:02x}", b))
                                    .collect::<Vec<String>>()
                                    .join(" ")
                            );
                        }
                    }
                }
            }
        }

        // tx was disconnected, so now we aggragate our data and return it.
        let mut surfaces = contexts
            .values()
            .flat_map(|ctx| ctx.surfaces.clone())
            .collect::<Vec<_>>();
        surfaces.sort_by(|(_, a), (_, b)| {
            (a.last_height.unwrap_or(0) * a.last_width.unwrap_or(0))
                .cmp(&(b.last_height.unwrap_or(0) * b.last_width.unwrap_or(0)))
        });

        for (_id, surface) in surfaces {
            if surface.xdg_surface.is_some()
                && surface.xdg_toplevel.is_some()
                && let Some(first_commit) = surface.first_commit
            {
                let duration = first_commit.duration_since(start_time);
                if let Ok(duration) = duration {
                    return Some(duration.as_millis());
                }
            }
        }
        None
    });

    (join_handle, tx)
}

fn get_dir_string(t: &EventType) -> &'static str {
    match t {
        EventType::ToClient => "-> clnt",
        _ => "-> comp",
    }
}

fn get_dir_error_string(t: &EventType) -> &'static str {
    match t {
        EventType::ToClient => "X> clnt",
        _ => "X> comp",
    }
}

fn parse_to_compositor(
    message: &mut &[u8],
    timestamp: SystemTime,
    context: &mut Context,
) -> Result<(), WaylandError> {
    let (obj_id, opcode, size, mut payload) = consume_wayland_message(message)?;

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
                    "wp_single_pixel_buffer_manager_v1" => {
                        Some(WaylandTypes::WpSinglePixelBufferManager)
                    }
                    "zwp_linux_dmabuf_v1" => Some(WaylandTypes::ZwpLinuxDmabuf),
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
                let surface_id = context
                    .xdg_surfaces
                    .get(&obj_id)
                    .ok_or(WaylandError::UnknownParameterObject(obj_id))?;
                let surface = context
                    .surfaces
                    .get_mut(surface_id)
                    .ok_or(WaylandError::UnknownParameterObject(*surface_id))?;

                surface.xdg_toplevel = Some(toplevel_id);
                #[cfg(debug_assertions)]
                eprintln!(
                    "-> comp: XdgSurface(obj{:x})::TopLevel obj{:x}",
                    obj_id, surface_id
                );
            }
            if opcode == 3 {
                // SetWindowGeometry
                let Some(&surface_id) = context.xdg_surfaces.get(&obj_id) else {
                    return Err(WaylandError::UnknownParameterObject(obj_id));
                };
                let surface = context
                    .surfaces
                    .get_mut(&surface_id)
                    .ok_or(WaylandError::UnknownParameterObject(surface_id))?;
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
                let surface = context
                    .surfaces
                    .get_mut(&obj_id)
                    .ok_or(WaylandError::UnknownParameterObject(obj_id))?;
                if surface.first_commit.is_none() {
                    surface.first_commit = Some(timestamp);
                }
                #[cfg(debug_assertions)]
                eprintln!("-> comp: Surface(obj{:x})::Commit", obj_id);
                return Ok(());
            }
            if opcode == 1 {
                // Attach
                let surface = context
                    .surfaces
                    .get_mut(&obj_id)
                    .ok_or(WaylandError::UnknownParameterObject(obj_id))?;
                let buffer_id = consume_u32(&mut payload)?;

                let Some(buffer) = context.buffers.get(&buffer_id) else {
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
        Some(WaylandTypes::ZwpLinuxDmabuf) => {
            if opcode == 1 {
                // CreateParams
                let id: u32 = consume_u32(&mut payload)?;
                context
                    .object_type_registry
                    .insert(id, WaylandTypes::ZwpLinuxBufferParams);
            }
        }
        Some(WaylandTypes::ZwpLinuxBufferParams) => {
            if opcode == 2 {
                // Create
                let width = consume_u32(&mut payload)?;
                let height = consume_u32(&mut payload)?;

                context
                    .pending_dma_buffs
                    .push_back(BufferInfo { height, width });
            } else if opcode == 3 {
                // CreateImmediate
                let id = consume_u32(&mut payload)?;
                let width = consume_u32(&mut payload)?;
                let height = consume_u32(&mut payload)?;

                context.buffers.insert(id, BufferInfo { height, width });
                context
                    .object_type_registry
                    .insert(id, WaylandTypes::Buffer);
            }
        }
        Some(WaylandTypes::WpSinglePixelBufferManager) => {
            if opcode == 1 {
                // create_u32_rgba_buffer
                let id: u32 = consume_u32(&mut payload)?;

                context
                    .object_type_registry
                    .insert(id, WaylandTypes::WpSinglePixelBufferManager);
                context.buffers.insert(
                    id,
                    BufferInfo {
                        height: 1,
                        width: 1,
                    },
                );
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
    let (obj_id, opcode, size, mut payload) = consume_wayland_message(&mut *message)?;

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
                let surface = context
                    .surfaces
                    .get_mut(&obj_id)
                    .ok_or(WaylandError::UnknownParameterObject(obj_id))?;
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
        Some(WaylandTypes::ZwpLinuxBufferParams) => {
            if opcode == 0 {
                // Created
                let buffer_id = consume_u32(&mut payload)?;
                let buffer_info = context.pending_dma_buffs.pop_front();

                if let Some(buffer_info) = buffer_info {
                    context.buffers.insert(buffer_id, buffer_info);
                    context
                        .object_type_registry
                        .insert(buffer_id, WaylandTypes::Buffer);
                } else {
                    // We seem to have received a success for a buffer we didn't create
                    return Err(WaylandError::UnexpectedMessage);
                }
            }
            if opcode == 1 {
                // Failed
                // -> Discard the pending buffer
                context.pending_dma_buffs.pop_front();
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
    match payload[0..4].try_into() {
        Ok(ary) => {
            let value = u32::from_ne_bytes(ary);
            *payload = &payload[4..];
            return Ok(value);
        }
        Err(_) => {
            return Err(WaylandError::MalformedMessage);
        }
    }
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

fn consume_wayland_message<'a>(
    payload: &mut &'a [u8],
) -> Result<(u32, u16, usize, &'a [u8]), WaylandError> {
    let obj_bytes: Result<[u8; 4], TryFromSliceError> = payload[0..4].try_into();
    let op_bytes: Result<[u8; 2], TryFromSliceError> = payload[4..6].try_into();
    let size_bytes: Result<[u8; 2], TryFromSliceError> = payload[6..8].try_into();

    if let Ok(obj_bytes) = obj_bytes
        && let Ok(op_bytes) = op_bytes
        && let Ok(size_bytes) = size_bytes
    {
        let size = u16::from_ne_bytes(size_bytes) as usize;
        if payload.len() < (size) {
            return Err(WaylandError::BufferTooSmall);
        }
        let ret = Ok((
            u32::from_ne_bytes(obj_bytes),
            u16::from_ne_bytes(op_bytes),
            size,
            &payload[8..size],
        ));
        *payload = &payload[size..];
        ret
    } else {
        Err(WaylandError::BufferTooSmall)
    }
}

struct Context {
    object_type_registry: std::collections::HashMap<u32, WaylandTypes>,
    surfaces: std::collections::HashMap<u32, SurfaceInfo>,
    xdg_surfaces: std::collections::HashMap<u32, u32>,
    buffers: std::collections::HashMap<u32, BufferInfo>,
    pending_dma_buffs: std::collections::VecDeque<BufferInfo>,
}

impl Context {
    fn new() -> Self {
        let mut ret = Self {
            object_type_registry: std::collections::HashMap::<u32, WaylandTypes>::new(),
            surfaces: std::collections::HashMap::<u32, SurfaceInfo>::new(),
            xdg_surfaces: std::collections::HashMap::<u32, u32>::new(),
            buffers: std::collections::HashMap::<u32, BufferInfo>::new(),
            pending_dma_buffs: std::collections::VecDeque::<BufferInfo>::new(),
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
    WpSinglePixelBufferManager,
    ZwpLinuxDmabuf,
    ZwpLinuxBufferParams,
}

#[derive(Copy, Clone, Debug)]
enum CallbackType {
    Sync,
}

#[derive(Clone)]
struct SurfaceInfo {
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
    BufferTooSmall,
    MalformedMessage,
    UnexpectedMessage,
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
    pub fn new(
        connection_id: u32,
        event_type: EventType,
        timestamp: SystemTime,
        payload: Vec<u8>,
    ) -> Self {
        Self {
            connection_id,
            event_type,
            timestamp,
            payload,
        }
    }
}
