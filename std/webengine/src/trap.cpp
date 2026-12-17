// SPDX-License-Identifier: Apache-2.0
// GL3: a TRAP harness around the engine's main thread when Mesa is linked in. P.I.P.S. calls Mesa makes there (EGL's
// start-up, its shader cache's files) push onto the cleanup stack, which panics E32USER-CBase 66 without a TRAP; a C
// program's crt0 gives main one, std's start-up (a cleanup stack only) doesn't. This file is built with VFP, so the
// TRAP is build's overlay one (toolchain/overlay/e32cmn.h): NeoTrapFp keeps d8-d15 across a leave. The SDK's headers
// have no overlay, hence the two lines below.
#include <e32std.h>

extern "C" TInt NeoTrapFp(TTrap* aThis, TInt& aResult) __attribute__((returns_twice));
struct TNeoTrapFp { TTrap iTrap; TUint64 iFp[8]; };

// aMain() under a TRAP; *aLeave is the leave code (KErrNone without one). A leave out of it skips the Rust frames'
// destructors: P.I.P.S. turns its own leaves into errno, so only a bug gets here.
extern "C" int neowebe_trapped(int (*aMain)(void), int* aLeave)
	{
	TInt leave = KErrNone;
	volatile int r = 0;
	TNeoTrapFp t;
	if (NeoTrapFp(&t.iTrap, leave) == 0)
		{
		r = aMain();
		TTrap::UnTrap();
		}
	*aLeave = leave;
	return r;
	}
