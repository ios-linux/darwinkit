// x86Sim: lists for simax's snapshot (host side tools/launcher/core/src/ax.rs, protocol docs/protocols/SIMAX.md).
//
// A table or collection view that is on screen but shows no cell gives the walk nothing: what is left of the screen
// (navigation and tab bars) reads as a finished, empty page, while the app is usually still loading the rows (the
// Files app's On My iPhone fills in a moment later). simax.m's walk asks simax_list_without_cells() for every view it
// enters and, when it says so, lists the view itself as a `list` element marked `empty`, so that an agent knows to
// wait_for the rows instead of concluding there are none. (A list that is empty for good looks the same: the mark says
// no cells, not why.)
#include <TargetConditionals.h>
#if TARGET_OS_WATCH
#include <AvailabilityInternal.h>
#undef __API_UNAVAILABLE_PLATFORM_watchos
#define __API_UNAVAILABLE_PLATFORM_watchos watchos,introduced=2.0
#endif
#import <UIKit/UIKit.h>

// Whether v is a table or collection view of a usable size with no visible cell
BOOL simax_list_without_cells(UIView* v) {
	Class table = NSClassFromString(@"UITableView"), collection = NSClassFromString(@"UICollectionView");
	if (!((table && [v isKindOfClass:table]) || (collection && [v isKindOfClass:collection]))) return NO;
	if (v.bounds.size.width < 44 || v.bounds.size.height < 44) return NO;
	if (![v respondsToSelector:@selector(visibleCells)]) return NO;
	NSArray* cells = nil;
	@try { cells = [(id)v visibleCells]; } @catch (id ex) { return NO; }
	for (UIView* c in cells)
		if (!c.hidden && c.alpha >= 0.01) return NO;
	return YES;
}
