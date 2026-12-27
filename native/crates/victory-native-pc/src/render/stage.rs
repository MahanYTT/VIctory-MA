/// A program's place in the pipeline. `Quad` is a pixel program that leaves out the pixels the quad mask leaves out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Stage {
    Quad,
    Vertex,
    Pixel,
    Compute,
    Mesh,
}
