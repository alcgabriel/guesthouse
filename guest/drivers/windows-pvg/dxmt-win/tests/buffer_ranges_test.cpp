// SPDX-License-Identifier: MIT
#include "../pvg_buffer_ranges.hpp"
#include <cassert>
#include <chrono>
#include <cstdio>
#include <random>
#include <vector>

struct Allocation {
  uint64_t base, bytes;
  uint64_t gpuAddress() const { return base; }
  uint64_t length() const { return bytes; }
};

// The rules of the class, without its short cuts. newest last.
static Allocation *slow(const std::vector<Allocation *> &live, uint64_t address, uint64_t bytes, bool most) {
  Allocation *best = nullptr;
  uint64_t held = 0;
  for (auto *a : live) {
    if (address < a->base || address - a->base >= a->bytes)
      continue;
    const uint64_t has = std::min(bytes, a->bytes - (address - a->base));
    if (has == bytes ? held < bytes || a->base >= best->base : most && (has > held || (has == held && a->base >= best->base)))
      best = a, held = has;
  }
  return best;
}

static void random_ranges() {
  std::mt19937 rng(7);
  std::vector<Allocation> all(400);
  std::vector<Allocation *> live;
  PvgBufferRanges<Allocation> ranges;
  for (unsigned step = 0; step < 60000; step++) {
    if (step % 3 == 0) {
      auto *a = &all[rng() % all.size()];
      auto at = std::find(live.begin(), live.end(), a);
      if (at != live.end()) {
        ranges.erase(a);
        live.erase(at);
      } else {
        // Few places, so that many share an address or lie in one another.
        *a = {0x1000 + rng() % 64 * 16, rng() % 8 ? 1 + rng() % 64 : 1 + rng() % 1200};
        ranges.insert(a);
        live.push_back(a);
      }
    }
    const uint64_t address = 0xf00 + rng() % 0x900, bytes = 1 + rng() % (rng() % 4 ? 40 : 1500);
    for (bool most : {false, true}) {
      uint64_t offset = 1;
      auto *want = slow(live, address, bytes, most);
      auto *got = most ? ranges.lookupMost(address, offset, bytes) : ranges.lookup(address, offset, bytes);
      assert(got == want && offset == (want ? address - want->base : 0));
    }
  }
}

// Addresses in no buffer, as programs pass them, must not walk through all.
static void misses() {
  std::vector<Allocation> all(200000);
  PvgBufferRanges<Allocation> ranges;
  Allocation large{1ull << 20, 1ull << 30};
  ranges.insert(&large);
  for (uint64_t i = 0; i < all.size(); i++) {
    all[i] = {(1ull << 31) + i * 0x20000, 0x10000};
    ranges.insert(&all[i]);
  }
  const auto start = std::chrono::steady_clock::now();
  uint64_t offset;
  for (uint64_t i = 0; i < 100000; i++) {
    const uint64_t gap = (1ull << 31) + (i * 7919 % all.size()) * 0x20000 + 0x18000;
    assert(!ranges.lookup(gap, offset) && !ranges.lookupMost(gap, offset, 1 << 20));
    assert(ranges.lookupMost(gap - 0x18000, offset, 1 << 20));
  }
  // 60 billion steps if they did.
  assert(std::chrono::steady_clock::now() - start < std::chrono::seconds(20));
}

int main() {
  PvgBufferRanges<Allocation> ranges;
  Allocation old{0x100000, 0x400000}, alias = old;
  Allocation inner{0x200000, 0x10000}, short_alias{old.base, 64};
  uint64_t offset = 1;
  ranges.insert(&old);
  ranges.insert(&alias);
  assert(ranges.lookup(alias.base, offset) == &alias && offset == 0);
  ranges.erase(&old);
  assert(ranges.lookup(alias.base + 4, offset) == &alias && offset == 4);
  ranges.insert(&inner);
  ranges.insert(&short_alias);
  assert(ranges.lookup(alias.base, offset) == &short_alias);
  assert(ranges.lookup(alias.base, offset, 64) == &short_alias);
  assert(ranges.lookup(alias.base + 4, offset, 61) == &alias && offset == 4);
  assert(ranges.lookup(inner.base, offset, 0x10001) == &alias && offset == 0x100000);
  assert(!ranges.lookup(alias.base + 1, offset, UINT64_MAX) && offset == 0);
  assert(!ranges.lookup(alias.base + 1, offset, alias.bytes) && offset == 0);

  // A mesh pool and its first mesh can share a base address. The index
  // view covers the pool, including meshes beyond the first allocation.
  Allocation pool{0x100683a0000, 256u << 20}, mesh{pool.base, 0x15410};
  ranges.insert(&pool);
  ranges.insert(&mesh);
  assert(ranges.lookup(pool.base, offset, pool.bytes) == &pool && offset == 0);
  assert(ranges.lookup(pool.base, offset, mesh.bytes) == &mesh && offset == 0);
  ranges.erase(&pool);
  assert(!ranges.lookup(pool.base, offset, pool.bytes));
  ranges.erase(&mesh);
  assert(ranges.lookup(alias.base + 64, offset) == &alias && offset == 64);
  assert(ranges.lookup(inner.base, offset) == &inner && offset == 0);
  assert(ranges.lookup(0x300000, offset) == &alias && offset == 0x200000);
  assert(!ranges.lookup(0x500000, offset) && offset == 0);
  ranges.erase(&inner);
  ranges.erase(&short_alias);
  assert(ranges.lookup(alias.base, offset) == &alias);
  ranges.erase(&alias);
  assert(!ranges.lookup(0x200000, offset));

  // Views longer than what exists. The rest of the pool is longer than the
  // mesh at its start, which is newer, and than the buffer around both.
  ranges.insert(&pool);
  ranges.insert(&mesh);
  assert(ranges.lookupMost(pool.base, offset, pool.bytes + 2) == &pool && offset == 0);
  assert(ranges.lookupMost(pool.base + 6, offset, UINT64_MAX) == &pool && offset == 6);
  Allocation around{pool.base - 0x10000, 0x20000};
  ranges.insert(&around);
  assert(ranges.lookupMost(pool.base, offset, pool.bytes + 2) == &pool && offset == 0);
  ranges.erase(&pool);
  assert(ranges.lookupMost(pool.base, offset, pool.bytes) == &mesh && offset == 0);
  assert(ranges.lookupMost(pool.base + 0x8000, offset, pool.bytes) == &mesh && offset == 0x8000);
  ranges.erase(&mesh);
  assert(ranges.lookupMost(pool.base, offset, pool.bytes) == &around && offset == 0x10000);
  // A view that fits gets what lookup finds, one of no buffer nothing.
  Allocation twin = around;
  ranges.insert(&twin);
  for (uint64_t bytes : {uint64_t(1), uint64_t(0x10000)})
    assert(ranges.lookupMost(pool.base, offset, bytes) == ranges.lookup(pool.base, offset, bytes));
  assert(ranges.lookupMost(pool.base, offset, pool.bytes) == &twin);
  assert(!ranges.lookupMost(pool.base + 0x10000, offset, 4) && offset == 0);
  assert(!ranges.lookupMost(0, offset, 4) && offset == 0);
  random_ranges();
  misses();
  puts("Overlapping, nested and replaced D3D12 VA ranges passed");
}
