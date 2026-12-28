//! The calls about a region's pages that are still on their way (Late.zig).

const abi = @import("abi.zig");
const kernel = @import("kernel.zig");
const Late = @import("Late.zig");
const Region = @import("Region.zig");

const E = kernel.E;
const page_size = kernel.page_size;

/// The runs copied to or from the caller at a time, and the longest one call
/// waits for a page to be asked for.
const at_once = 128;
const longest_wait_ms = 1000;

fn failed(argument: anytype, failure: abi.Failure) c_int {
    argument.failure = failure;
    return 0;
}

/// Makes the runs late, or says that those still late never come, or has what
/// waits told anew. Pages are made late only while no vmm runs the machine, as write() lays them.
pub fn late(argument: *abi.Late) c_int {
    kernel.lock.hold();
    const region = Region.find(&argument.region) orelse {
        kernel.lock.release();
        return failed(argument, .no_such_region);
    };
    if (argument.is == .lost or argument.is == .untold) {
        const pages = Late.of(region);
        region.pin();
        kernel.lock.release();
        defer region.unpin();
        if (pages) |found| if (argument.is == .lost) found.lose() else found.tellAgain(region);
        return failed(argument, .none);
    }
    const laying = region.memory;
    if (argument.is != .marked or (laying != null and laying.?.isSealed())) {
        kernel.lock.release();
        return if (argument.is != .marked) -E.INVAL else failed(argument, .region_in_use);
    }
    const pages = Late.made(region) orelse {
        kernel.lock.release();
        return -E.NOMEM;
    };
    if (laying) |memory| memory.beginLaying();
    region.pin();
    region.beginWriting();
    kernel.lock.release();
    defer region.unpin();
    defer region.endWriting();
    defer if (laying) |memory| memory.endLaying();
    const answer = markRuns(pages, region, argument.runs, argument.count);
    if (answer != 0) return answer;
    return failed(argument, .none);
}

fn markRuns(pages: *Late, region: *Region, from: u64, count: u64) c_int {
    const held = kernel.heap.many(abi.Pages, at_once) orelse return -E.NOMEM;
    defer kernel.heap.free(held);
    var done: u64 = 0;
    while (done < count) {
        // Typed: @min with a small constant is a u8, which the bytes of the
        // runs do not fit in.
        const now: u64 = @min(count - done, at_once);
        const copied = kernel.heap.copyFromUser(held, from +% done *% @sizeOf(abi.Pages), now * @sizeOf(abi.Pages));
        if (copied != 0) return copied;
        for (held[0..now]) |run| {
            if (run.from % page_size != 0 or run.size % page_size != 0) return -E.INVAL;
            const first = run.from / page_size;
            const length = run.size / page_size;
            if (first > region.pages or length > region.pages - first) return -E.INVAL;
            pages.mark(region, first, length);
        }
        done += now;
    }
    return 0;
}

/// Lays pages that were late, whether or not a vmm runs the machine.
pub fn arrive(argument: *abi.Write) c_int {
    kernel.lock.hold();
    const region = Region.find(&argument.region) orelse {
        kernel.lock.release();
        return failed(argument, .no_such_region);
    };
    region.pin();
    kernel.lock.release();
    defer region.unpin();
    argument.written = argument.size;
    const pages = Late.of(region) orelse return failed(argument, .none);
    if (pages.isLost()) return failed(argument, .pages_lost);
    var no_room = false;
    const answer = pages.arrive(region, argument.from / page_size, argument.size / page_size, argument.buffer, &argument.written, &no_room);
    if (answer != 0) return answer;
    return failed(argument, if (no_room) .no_room else .none);
}

/// Tells the late pages that something waits for, each once, and how many are
/// still late; waits for one at most as long as the caller says.
pub fn awaited(argument: *abi.Awaited) c_int {
    kernel.lock.hold();
    const region = Region.find(&argument.region) orelse {
        kernel.lock.release();
        return failed(argument, .no_such_region);
    };
    region.pin();
    kernel.lock.release();
    defer region.unpin();
    argument.count = 0;
    argument.left = 0;
    const pages = Late.of(region) orelse return failed(argument, .none);
    const most: u64 = @min(argument.capacity, at_once);
    if (argument.wait_ms != 0) pages.waitAsked(@min(argument.wait_ms, longest_wait_ms));
    if (most != 0) {
        const held = kernel.heap.many(abi.Pages, most) orelse return -E.NOMEM;
        defer kernel.heap.free(held);
        argument.count = pages.told(held[0..most]);
        if (argument.count != 0 and kernel.heap.copyToUser(argument.runs, held, argument.count * @sizeOf(abi.Pages)) != 0) return -E.FAULT;
    }
    argument.left = Late.remaining(region);
    return failed(argument, .none);
}
