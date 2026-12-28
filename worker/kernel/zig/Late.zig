//! The pages of a region that are still on their way: a machine that moved
//! here runs before all of its memory has come, and whoever touches a page
//! that has not (the machine, its disks' server or its nets) waits until it is
//! laid. What the region has at such a page is what an earlier round of the
//! move brought, which nobody may see.

const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const Away = @import("Away.zig");
const Chain = @import("Chain.zig");
const Region = @import("Region.zig");

const Late = @This();

const E = kernel.E;
const page_size = kernel.page_size;
const group = 64;

/// The pages copied for one group and not laid yet.
const Fresh = [group]?*kernel.Page;

/// A bit for each page of the region that has not come. Changed only under
/// the page's bucket lock.
pages: [*]u64,
/// A bit for each late page a fault has asked for, and for each of those that
/// `told` has not told yet. A page asked for is told once.
asked: [*]u64,
untold: [*]u64,
words: u64,
left: u64,
/// How many bits `untold` has: what `told` waits on.
waiting: u64,
/// 1 once the pages still late never come: touching one fails from then on.
lost: u32,

pub fn of(region: *const Region) ?*Late {
    return @atomicLoad(?*Late, &region.late, .acquire);
}

/// The region's late pages, made when it has none yet. Under the module's lock.
pub fn made(region: *Region) ?*Late {
    if (of(region)) |late| return late;
    const late = kernel.heap.make(Late) orelse return null;
    const bits = kernel.heap.words(3 * region.words) orelse {
        kernel.heap.free(late);
        return null;
    };
    late.* = .{
        .pages = bits,
        .asked = bits + region.words,
        .untold = bits + 2 * region.words,
        .words = region.words,
        .left = 0,
        .waiting = 0,
        .lost = 0,
    };
    @atomicStore(?*Late, &region.late, late, .release);
    return late;
}

pub fn free(late: *Late) void {
    kernel.heap.free(late.pages);
    kernel.heap.free(late);
}

/// How many of the region's pages have not come.
pub fn remaining(region: *const Region) u64 {
    const late = of(region) orelse return 0;
    return @atomicLoad(u64, &late.left, .acquire);
}

fn bitOf(index: u64) u64 {
    return @as(u64, 1) << @intCast(index % 64);
}

/// The bits of the pages from `index` to `end`, both of one word.
fn bitsOf(index: u64, end: u64) u64 {
    const count = end - index;
    return if (count == 64) ~@as(u64, 0) else ((@as(u64, 1) << @intCast(count)) - 1) << @intCast(index % 64);
}

/// Counted bit by bit: a kernel has no __popcountdi2 for the compiler to call.
fn countOf(bits: u64) u64 {
    var left = bits;
    var count: u64 = 0;
    while (left != 0) : (left &= left - 1) count += 1;
    return count;
}

pub fn has(late: *const Late, index: u64) bool {
    return @atomicLoad(u64, &late.pages[index / 64], .acquire) & bitOf(index) != 0;
}

/// Whether the page at `index` has not come. Under its bucket lock.
pub fn isLate(region: *const Region, index: u64) bool {
    const late = of(region) orelse return false;
    return late.has(index);
}

/// Makes pages late, and unmaps them everywhere: every access to one from
/// then on faults and waits. Only while no vmm runs the region's machine.
pub fn mark(late: *Late, region: *Region, first: u64, count: u64) void {
    var index = first;
    const end = first + count;
    while (index < end) {
        const group_end = @min(end, (index | (group - 1)) + 1);
        const bits = bitsOf(index, group_end);
        const word = index / 64;
        const bucket = Region.bucketOf(index);
        kernel.lock.holdBucket(region.table, bucket);
        const was = @atomicRmw(u64, &late.pages[word], .Or, bits, .acq_rel);
        _ = @atomicRmw(u64, &late.asked[word], .And, ~bits, .monotonic);
        _ = @atomicRmw(u64, &late.left, .Add, countOf(bits & ~was), .acq_rel);
        region.zap(index, group_end - index);
        kernel.lock.releaseBucket(region.table, bucket);
        index = group_end;
        kernel.page.resched();
    }
}

/// Pages of one word that have come, or that nobody waits for any more:
/// whoever waits for one goes on. Under the word's bucket lock.
fn settle(late: *Late, word: u64, bits: u64) void {
    const was = @atomicRmw(u64, &late.pages[word], .And, ~bits, .acq_rel);
    if (was & bits == 0) return;
    _ = @atomicRmw(u64, &late.left, .Sub, countOf(was & bits), .acq_rel);
    if (@atomicLoad(u64, &late.asked[word], .monotonic) & bits != 0) kernel.late.wake(&late.pages[word]);
}

/// The page at `index` was given back by the machine, or written anew
/// before it ran: it is late no more. Under its bucket lock.
pub fn forget(region: *const Region, index: u64) void {
    const late = of(region) orelse return;
    if (late.has(index)) late.settle(index / 64, bitOf(index));
}

fn ask(late: *Late, index: u64) void {
    const bit = bitOf(index);
    if (@atomicRmw(u64, &late.asked[index / 64], .Or, bit, .acq_rel) & bit != 0) return;
    _ = @atomicRmw(u64, &late.untold[index / 64], .Or, bit, .acq_rel);
    _ = @atomicRmw(u64, &late.waiting, .Add, 1, .acq_rel);
    kernel.late.wake(&late.waiting);
}

/// Answers a fault on a page that has not come: asks for the page and waits,
/// as the fault may wait. Called with the page's bucket lock held, and lets
/// it go. The region is pinned while the fault waits, so that it stays though
/// the fault's own lock is dropped.
pub fn waited(late: *Late, region: *Region, index: u64, fault: *kernel.VmFault, current: ?*kernel.Page) c_int {
    const bucket = Region.bucketOf(index);
    if (@atomicLoad(u32, &late.lost, .acquire) != 0) {
        kernel.lock.releaseBucket(region.table, bucket);
        return -E.IO;
    }
    // page_mkwrite can neither drop its lock nor be retried: the access
    // faults again as not present, through ->fault, which can.
    if (current != null) {
        region.zap(index, 1);
        kernel.lock.releaseBucket(region.table, bucket);
        return @intCast(kernel.fault.nopage());
    }
    late.ask(index);
    const way = kernel.fault.waiting(fault);
    if (way == .not_at_all) {
        kernel.lock.releaseBucket(region.table, bucket);
        return @intCast(kernel.fault.retry());
    }
    region.pin();
    kernel.lock.releaseBucket(region.table, bucket);
    if (way == .after_release) kernel.fault.release(fault);
    kernel.late.wait(&late.pages[index / 64], bitOf(index), &late.lost);
    region.unpin();
    return @intCast(if (way == .after_release) kernel.fault.retry() else kernel.fault.nopage());
}

/// Lays pages that were late into the region's own layer, from `buffer` or as
/// zeros when it is 0, while the machine may already run. A page that is not
/// late, or no longer, is left as it is, so that a page may come twice and a
/// late copy never replaces what the machine wrote since. A late page is
/// mapped nowhere, so nothing is unmapped here.
pub fn arrive(late: *Late, region: *Region, first: u64, count: u64, buffer: u64, laid: *u64, no_room: *bool) c_int {
    if (first > region.pages or count > region.pages - first) return -E.INVAL;
    // On the heap: a copy from the caller may fault, on the same kernel stack.
    const fresh = kernel.heap.make(Fresh) orelse return -E.NOMEM;
    defer kernel.heap.free(fresh);
    var index = first;
    const end = first + count;
    var failed: c_int = 0;
    while (index < end and failed == 0 and !no_room.*) {
        const group_end = @min(end, (index | (group - 1)) + 1);
        const wanted = @atomicLoad(u64, &late.pages[index / 64], .acquire) & bitsOf(index, group_end);
        if (wanted != 0) {
            const from = if (buffer == 0) 0 else buffer + (index - index % 64 - first) *% page_size;
            failed = late.arriveGroup(region, index / 64, wanted, from, fresh, no_room);
        }
        if (failed == 0 and !no_room.*) index = group_end;
        kernel.page.resched();
    }
    laid.* = (index - first) * page_size;
    return failed;
}

/// The pages `wanted` of one word; `buffer` is where the word's first page
/// would be. They are copied from the caller with no lock held, since the copy
/// may fault.
fn arriveGroup(late: *Late, region: *Region, word: u64, wanted: u64, buffer: u64, fresh: *Fresh, no_room: *bool) c_int {
    fresh.* = @splat(null);
    defer for (fresh) |page| {
        if (page) |left| kernel.page.put(left);
    };
    var bits = wanted;
    while (bits != 0) : (bits &= bits - 1) {
        const at: u64 = @ctz(bits);
        if (buffer == 0) continue;
        const page = kernel.page.new() orelse return -E.NOMEM;
        fresh[at] = page;
        const failed = kernel.page.fromUser(page, buffer +% at * page_size);
        if (failed != 0) return failed;
    }
    if (buffer != 0 and Away.limited() and !Away.roomWithin(countOf(wanted), Away.room_bound_ms)) {
        no_room.* = true;
        return 0;
    }
    const failed = late.lay(region, word, wanted, fresh, buffer == 0);
    if (Away.limited()) Away.nudge();
    return failed;
}

/// Takes from `fresh` each page it lays.
fn lay(late: *Late, region: *Region, word: u64, wanted: u64, fresh: *Fresh, zeros: bool) c_int {
    const bucket = Region.bucketOfWord(word);
    kernel.lock.holdBucket(region.table, bucket);
    defer kernel.lock.releaseBucket(region.table, bucket);
    const own = @atomicLoad(*Chain, &region.chain, .acquire).top();
    var bits = wanted & @atomicLoad(u64, &late.pages[word], .acquire);
    var came: u64 = 0;
    defer late.settle(word, came);
    while (bits != 0) : (bits &= bits - 1) {
        const at: u64 = @ctz(bits);
        const page = if (zeros) kernel.page.zero() else fresh[at].?;
        const failed = kernel.store.set(own.store, word * 64 + at, page);
        if (failed != 0) return failed;
        fresh[at] = null;
        region.markWritten(word * 64 + at);
        came |= bitOf(at);
    }
    return 0;
}

/// The runs of pages asked for since this was last asked, at most `into.len`:
/// how many. What does not fit is told next time.
pub fn told(late: *Late, into: []abi.Pages) u64 {
    var count: u64 = 0;
    var word: u64 = 0;
    while (word < late.words and @atomicLoad(u64, &late.waiting, .acquire) != 0) : (word += 1) {
        if (@atomicLoad(u64, &late.untold[word], .monotonic) == 0) continue;
        const taken = @atomicRmw(u64, &late.untold[word], .Xchg, 0, .acq_rel);
        _ = @atomicRmw(u64, &late.waiting, .Sub, countOf(taken), .acq_rel);
        var bits = taken & @atomicLoad(u64, &late.pages[word], .acquire);
        while (bits != 0) : (bits &= bits - 1) {
            const from = (word * 64 + @ctz(bits)) * page_size;
            if (count != 0 and into[count - 1].from + into[count - 1].size == from) {
                into[count - 1].size += page_size;
            } else if (count < into.len) {
                into[count] = .{ .from = from, .size = page_size };
                count += 1;
            } else {
                _ = @atomicRmw(u64, &late.untold[word], .Or, bits, .acq_rel);
                _ = @atomicRmw(u64, &late.waiting, .Add, countOf(bits), .acq_rel);
                return count;
            }
        }
    }
    return count;
}

/// Has `told` tell every page that something waits for, those it told already
/// too: the worker it told them to has started again.
pub fn tellAgain(late: *Late, region: *const Region) void {
    var word: u64 = 0;
    while (word < late.words) : (word += 1) {
        if (@atomicLoad(u64, &late.asked[word], .monotonic) == 0) continue;
        const bucket = Region.bucketOfWord(word);
        kernel.lock.holdBucket(region.table, bucket);
        const bits = @atomicLoad(u64, &late.asked[word], .monotonic) & @atomicLoad(u64, &late.pages[word], .acquire);
        const was = @atomicRmw(u64, &late.untold[word], .Or, bits, .acq_rel);
        _ = @atomicRmw(u64, &late.waiting, .Add, countOf(bits & ~was), .acq_rel);
        kernel.lock.releaseBucket(region.table, bucket);
    }
    kernel.late.wake(&late.waiting);
}

/// Waits at most `ms` until a page is asked for that `told` has not told.
pub fn waitAsked(late: *Late, ms: u32) void {
    kernel.late.waitAsked(&late.waiting, ms);
}

/// The pages still late never come: whoever waits for one, or touches one
/// later, gets a bus error instead.
pub fn lose(late: *Late) void {
    @atomicStore(u32, &late.lost, 1, .release);
    var word: u64 = 0;
    while (word < late.words) : (word += 1) {
        if (@atomicLoad(u64, &late.asked[word], .acquire) != 0) kernel.late.wake(&late.pages[word]);
    }
}

pub fn isLost(late: *const Late) bool {
    return @atomicLoad(u32, &late.lost, .acquire) != 0;
}
