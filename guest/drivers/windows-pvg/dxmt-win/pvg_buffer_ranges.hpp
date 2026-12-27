// SPDX-License-Identifier: MIT
#pragma once
#include <algorithm>
#include <cstdint>
#include <iterator>
#include <map>

// The live buffers by GPU address. The device's residency lock protects it, so
// searches have to be short. Placed resources may overlap, even at their first
// byte. Of those that hold what is asked, the one that begins last is taken,
// and of several at one address the newest.
template<class Allocation>
class PvgBufferRanges {
  struct Entry {
    Allocation *allocation;
    uint64_t end;
    uint64_t reach; // the last end of this one and all before it
  };
  using Ranges = std::multimap<uint64_t, Entry>;
  Ranges ranges_;

  // Only buffers inside the one that came or went can change.
  void update(typename Ranges::iterator it) {
    uint64_t before = it == ranges_.begin() ? 0 : std::prev(it)->second.reach;
    for (; it != ranges_.end(); ++it) {
      const uint64_t reach = std::max(before, it->second.end);
      if (reach == it->second.reach)
        break;
      it->second.reach = before = reach;
    }
  }

public:
  void insert(Allocation *allocation) {
    const uint64_t base = allocation->gpuAddress();
    update(ranges_.emplace(base, Entry{allocation, base + allocation->length(), 0}));
  }

  void erase(Allocation *allocation) {
    auto range = ranges_.equal_range(allocation->gpuAddress());
    for (auto it = range.first; it != range.second; ++it) {
      if (it->second.allocation == allocation) {
        update(ranges_.erase(it));
        break;
      }
    }
  }

  // The one that holds all of a range, or, when none does, the one with the
  // most of it. A pool and its first mesh begin at one address, so the newest
  // alone could hold next to nothing.
  Allocation *lookupMost(uint64_t address, uint64_t &offset, uint64_t bytes) const {
    Allocation *best = nullptr;
    uint64_t most = 0;
    offset = 0;
    for (auto it = ranges_.upper_bound(address); it != ranges_.begin() && most < bytes;) {
      --it;
      // None from here on holds more.
      if (it->second.reach <= address || it->second.reach - address <= most)
        break;
      if (it->second.end > address && it->second.end - address > most) {
        most = it->second.end - address;
        offset = address - it->first;
        best = it->second.allocation;
      }
    }
    return best;
  }

  // The one that holds all of a range, or none.
  Allocation *lookup(uint64_t address, uint64_t &offset, uint64_t bytes = 1) const {
    for (auto it = ranges_.upper_bound(address); it != ranges_.begin();) {
      --it;
      if (it->second.reach <= address || it->second.reach - address < bytes)
        break;
      if (it->second.end > address && it->second.end - address >= bytes) {
        offset = address - it->first;
        return it->second.allocation;
      }
    }
    offset = 0;
    return nullptr;
  }
};
