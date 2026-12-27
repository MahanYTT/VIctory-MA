//! The renderer: what draws the game's frame (`docs/PC_RENDER.md`).
//!
//! The engine's own graphics functions are replaced as a whole: what they would have written as console commands is read from the
//! engine's state and recorded into D3D12 command lists of ours. No console command, table or descriptor is made or read on the way.
//!
//! * [`desc`]: a pipeline as the engine describes it (programs by hash, fixed-function state).
//! * [`plan`]: what a pipeline of ours wants set before a draw or dispatch, in root parameter order.
//! * [`pack`]: the finished PC programs and their binding data ([`bindings`]). [`rootsig`]: a pipeline's root signature and its plan, made
//!   of that data. [`pipelines`]: all of it for a description, and the pipeline state from a thread of its own ([`values`] and [`joined`]: which
//!   programs fit each other; [`formats`]: the engine's formats as the card has them). [`programs`]: the engine's pipeline objects.
//! * [`card`]: which card, and its device. [`space`]: the title's memory on the card, [`buffers`]: what the engine puts into it. [`textures`], [`targets`], [`views`]: what is
//!   drawn into and read from. [`files`]: the textures of the game's files. [`rays`]: the structures rays are traced through.
//! * [`device`]: what the engine takes for the console's device; [`objects`], [`resources`], [`samplers`]: what that gives it; [`sizes`], [`pace`],
//!   [`met`]: what it answers and hears.
//! * [`engine`]: what is read of the engine's state. [`recorder`]: draws, dispatches, clears, copies and queries, made of it; [`layouts`]: the
//!   barriers between them. [`submit`]: the lists on the card's queues. [`present`]: the end of a frame. [`screen`]: the window.
//! * [`hooks`]: the engine's functions that all this takes the place of, [`on256`]: numbers changed in others; [`start`]: how it gets there. [`sheet`]: what is in our textures,
//!   [`listing`]: what was drawn, [`crash`]: what the card was at when it stopped, [`driver`]: what the driver does about pipelines.
mod ahead;
pub mod bindings;
mod required;
pub(crate) mod buffers;
mod cached;
mod card;
mod collect;
pub(crate) mod clock;
pub(crate) mod compiled;
mod costs;
mod crash;
mod driver;
mod driver_profile;
pub(crate) mod created;
pub mod desc;
mod device;
pub mod formats;
pub mod joined;
pub mod pack;
pub mod pipelines;
pub mod plan;
pub(crate) mod pool;
pub mod rootsig;
pub mod values;
pub(crate) mod decode;
mod ends;
pub(crate) mod engine;
mod fast;
mod field;
mod finished;
mod given_back;
pub(crate) mod files;
mod files_card;
mod files_tiles;
pub mod frames;
pub(crate) mod handles;
mod hooks;
pub(crate) mod kept;
pub(crate) mod labels;
mod layouts;
pub(crate) mod libraries;
pub(crate) mod mapper;
mod met;
mod objects;
mod on256;
mod pace;
#[allow(dead_code)]
mod framepace;
pub mod pictures;
mod present;
pub(crate) mod dlss;
mod framegen;
pub(crate) mod reflex;
pub(crate) mod streamline;
#[allow(dead_code)]
mod streamline_abi;
mod listing;
mod looks;
mod screen;
mod twins;
mod sheet;
pub(crate) mod places;
mod prepare;
pub(crate) mod programs;
pub(crate) mod rays;
pub(crate) mod read_back;
pub(crate) mod recorder;
mod rectangles;
pub(crate) mod records;
pub(crate) mod resources;
mod sampler_places;
mod samplers;
mod sizes;
pub(crate) mod slow;
pub(crate) mod space;
mod start;
mod stock;
pub(crate) mod submit;
pub(crate) mod targets;
pub(crate) mod textures;
mod tokens;
mod trial;
mod turns;
pub(crate) mod views;
#[cfg(test)]
pub(crate) mod testgpu;
#[cfg(test)]
mod barriers_cost;

pub(crate) use files::Landing;
pub use collect::{Then, before_all, only_collects};
pub(crate) use prepare::before_the_card;
pub use prepare::{compile_everything, only_compiles};
pub use start::{Places, install};

/// Makes the device this renderer draws with. An error says what the PC's cards lack. Call once, before anything else asks for a device.
pub fn card() -> Result<(), String> {
    card::make().map_err(|e| format!("PC renderer: {e}"))
}

/// Skip the discovery list. Only programs actually drawn with are mandatory.
pub(crate) fn check_drawn(places: &Places, validated: Option<&pack::Pack>) -> Result<(), String> {
    let Some(folder) = start::folder(places) else { return Ok(()) };
    let path = folder.join(required::FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let opened;
    let pack = match validated {
        Some(existing) => existing,
        None => {
            opened = pack::Pack::open(&places.programs)?;
            &opened
        }
    };
    required::check(&bytes, |hash, stage| pack.has(hash, stage))
}

/// Wants pictures of everything this renderer draws into, at the end of the next frame: files whose names begin with `path`.
pub fn contact_sheet(path: &std::path::Path) {
    sheet::ask(path);
}

/// How many of the engine's pipelines are asked for and not made yet.
pub fn pipelines_waiting() -> u64 {
    hooks::pipelines_waiting()
}

/// How many bytes of the card's memory are in pictures that the engine gave up and that are not gone yet.
pub(crate) fn pictures_given_up() -> u64 {
    hooks::pictures_given_up()
}

/// So much memory of the card's may be in pictures the engine gave up for the change before when it hears of the next: a change may have it make
/// all of them anew, and there is not room for many sets of them.
pub(crate) const GIVEN_UP: u64 = 512 << 20;

/// How many bytes of memory the card has (0: there is no card yet).
pub(crate) fn card_memory() -> u64 {
    card::get().map_or(0, |card| card.memory)
}

/// What the game has of the card's memory, and what Windows gives it.
pub(crate) fn card_memory_used() -> Option<[u64; 2]> {
    card::memory_used()
}

/// How busy the card is, in percent, if its driver says so.
pub(crate) fn card_busy() -> Option<f32> {
    driver_profile::busy()
}

/// Where so many bytes of the game's files go that somebody wants at this address.
pub(crate) fn landing(at: usize, bytes: usize) -> Landing {
    handles::files().map_or(Landing::There, |files| files.landing(at, bytes))
}

/// They are there, or (`ok`) will not come.
pub(crate) fn landed(landing: Landing, bytes: usize, ok: bool) {
    if let (Landing::Texture(buffer, from), Some(files)) = (landing, handles::files()) {
        files.bytes_landed(&buffer, from, bytes, ok);
    }
}

/// Streamed memory goes back to its pool, and others get it: nothing of it may be seen any more.
pub(crate) fn memory_goes(address: usize, bytes: usize) {
    hooks::streamed_out(address, bytes);
}

/// For a game that stands still: how far the card's queues are, and what they wait for.
pub(crate) fn standing() -> Option<String> {
    hooks::standing()
}
