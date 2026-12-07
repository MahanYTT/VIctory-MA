#ifndef VICTORY_VIEW_HEAP_LAYOUT_INCLUDED
#define VICTORY_VIEW_HEAP_LAYOUT_INCLUDED

// Supplied by `apps/victory/build.rs` for both heap variants:
//   - 1000000u (PORTABLE_VIEWS, NVIDIA / capped heaps -> target/shader-replace/)
//   - 2097152u (UNCAPPED_VIEWS, AMD / uncapped heaps -> target/shader-replace/heap-2097152/)
#ifndef VICTORY_VIEW_HEAP_SIZE
#define VICTORY_VIEW_HEAP_SIZE 1000000u
#endif

static const uint NULL_SLOT = VICTORY_VIEW_HEAP_SIZE - 1u;

#endif
