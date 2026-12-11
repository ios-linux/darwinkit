# simhid: touch, buttons, keyboard and the simulator's other inputs

A phone's input runs through Apple's own `SimulatorHID.framework`, the one Xcode's simulators load, taken from the
user's Xcode.xip (core applesim.rs: CoreSimulator 1174.21's `Resources/Platforms/<platform>`, into
`$XDG_DATA_HOME/x86sim/applesim`). backboardd loads it from `SIMULATOR_HID_SYSTEM_MANAGER`
(SimulatorClient's `IndigoHIDSystemSpawnLoopback`); its `SimHIDSystem` adds the virtual HID services Apple's simulator
has (table below) and looks up `IndigoHIDRegistrationPort` to register its receive port. On a Mac the host's SimulatorKit
(Simulator / DeviceHub, through CoreSimulator's IndigoLegacyHIDServices) holds that port and sends "Indigo" Mach messages
to SimulatorHID. Here `host/indigohid` (launchd job `com.x86sim.indigohid`, MachServices `IndigoHIDRegistrationPort` and
`com.x86sim.indigohid.port`, started by SimulatorHID's registration) is that host: it reads x86Sim's input lines from
`simhid.sock` (protocol below) and sends the messages Xcode's SimulatorKit builds for them.

Clients: the launcher (`tools/launcher/core/src/hid.rs`), `x86sim serve`'s page, the MCP tools (sim_button, sim_crown,
sim_shake, sim_orientation, sim_biometric, sim_gamepad, sim_pointer, sim_system, sim_fold, tap, swipe, ...),
`x86sim ctl simtouch` (`x86sim tap|swipe|pinch|key|text|home|lock|crown|button|...|raw`; the
same `hid.rs`).

What is ours, and why:
- `host/indigohid/indigo.h`: SimulatorKit's `IndigoHIDMessageFor*` builders, byte for byte. `tests/indigo` checks 46
  cases against messages SimulatorKit built on a Mac (`tests/indigo/mac/indigodump.m`, `refresh.sh`).
- `host/indigohid/indigohid.c`: the line protocol; what the Mac's side does outside SimulatorHID: Shake, biometrics,
  StandBy (darwin notifications, as SimulatorCoreDevicePlugin / CoreSimulatorBridge post them), the hardware keyboard's
  connection (GraphicsServices' attached state), the device orientation (BackBoardServices' automation call, with Xcode's
  dthidd's entitlement `com.apple.backboardd.setDeviceOrientation`); the wheel gesture every viewer shares (`wheel.h`).
- `host/indigohid/hinge.m` (`X86SimHinge.framework`, iPhone Duo only: mksimdevice loads it for a device with two
  integrated displays, `X86SIM_APPLE_SIMHID` = Apple's): it runs Apple's SimulatorHID unchanged and adds the two services
  Apple's has none of, the hinge sensor (0xff0c/0x21) and locationd's CLAVPMonitor relay (0xff61/0x5b). No Mac runs a Duo
  runtime; the glue drives them with the darwin notifications `com.x86sim.hinge.report` / `.pose`.

Without Apple's parts (no Xcode.xip set up) a phone boots with no input at all: the boot says so and the host check
fails ("Apple's simulator parts"). Fix: `x86sim dev setup sdk --xip <Xcode.xip>` or `x86sim account download-xcode`.

## Indigo messages (CoreSimulator 1174.21, Xcode 27.2)

A message: `mach_msg_header_t` (bits COPY_SEND, no reply port, id 0, size = 0x20 + payloads x 0xa0), u32 payload size
(0xa0) at 0x18, u8 payload count at 0x1c, then the payloads (`IndigoHIDData`, packed) from 0x20: u32 type at +0, u64
timestamp (ns) at +4, u32 options at +0xc, the event union at +0x10 (its ObjC type encoding is in SimulatorHID), s8
parent index at +0x90, u8 flags at +0x91 (bit 0: has a timestamp).

| type | what | target (payload offset) | builder |
|---|---|---|---|
| 1 | watch gesture (+0x10 = 0x46, +0x14 gesture); visionOS look and pinch (+0x10 = 301 / 302) | +0x10 | ForWatchGesture; VisionDeviceKitExtension's PalomaCollection |
| 2 | button / key: +0x10 source (Indigo button code, 0x2710 keyboard, 0x2711 arbitrary), +0x14 op (1 down, 2 up), +0x1c usage, +0x20 keyboard type, +0x24 page | +0x18 | ForButton, ForKeyboardArbitrary, ForHIDArbitrary |
| 6 | scroll: +0x10 phase-ish, +0x14 / +0x1c / +0x24 dx dy dz; the crown / dial: +0xc 0x10, delta in dy | +0x2c | ForScrollEvent, ForDigitalCrownEvent, ForDigitalDialEvent |
| 0xb | digitizer: a hand and a finger per message (a second finger a third payload), mask at +0x18, x y at +0x1c | +0x4c | ForMouseNSEvent, ForTrackpadMoveEvent |
| 0x11 | pointer: deltas +0x10, buttons +0x28, children follow | +0x2c | ForPointerEventFromHIDEventRef, ForScrollEventFromHIDEventRef |
| 0x23 | game controller: 16 doubles from +0x10 (up down left right A B X Y L1 R1 L2 R2 LX LY RX RY) | the gamepad | ForGameControllerEvent |
| 0x7fff0001 | service op at +0x10 (1 create / 2 remove a touchscreen, 3 / 4 the trackpad, 5 / 6 the mouse, 7 / 8 CarPlay), target at +0x20; op 1: built in at +0x24, display UID from +0x25 | | ToCreate*/ToRemove* |

Targets (SimulatorHID's service map): touchscreen 0x32 (the built-in display's, created by the host: op 1 with screen
ID | 0x40000000; others by that ID), buttons 0x33 (Apple TV: the Siri Remotes' 21 / 24 / 27 / 30), crown 0x34, trackpad
0x35, mouse 0x36, keyboard 0x64, game controller 11..14, Dial 200, proximity 60, PalomaPose / SelectionStream /
Manipulator 300 / 301 / 302. An Indigo event for a target SimulatorHID does not know aborts backboardd.

SimulatorKit's facts the glue keeps: a touch message within 16 ms of the last one is dropped unless it changes the
contact (down / up); a touch keeps the edge it began on on every message (`IndigoHIDEdge` 1..4 top left bottom right:
the home indicator, Control / Notification Center); the keyboard type is the host keyboard's (3 on the reference Mac,
which leaves GraphicsServices' attached state alone; 0xcc..0xce would set it). The host creates the touchscreens once
SimulatorHID registers: the main display's built in (iPhone, iPad, Apple Watch, Vision Pro; none on an Apple TV, as
Apple's host there), an iPhone Duo's inner display not built in (target 0x40000003). visionOS: the gaze direction from
the point is a 90 degree wide view at the display's aspect (RealitySimulation's projection for the shown eye).

SimulatorHID registers once, at backboardd's start: the glue parks its port in a message on its own Mach service
(`com.x86sim.indigohid.port`), which launchd keeps while the job is not running, so a restarted glue gets it back.

## Socket protocol

```
Socket: $SIMHID_SOCKET (default <SIMULATOR_SHARED_RESOURCES_DIRECTORY>/simhid.sock), stream, any number of
clients, one text command per line. A path too long for sun_path (104 bytes, Darling's /Volumes/SystemRoot included)
is a symlink to /run/user/<uid>/x86sim-simhid-<SIMULATOR_UDID>.sock (next to the frame ring); clients resolve it
before connecting (Linux's own limit is 108):
  ping                           readiness probe, answered at once with one line: "pong hid=1" once Apple's
                                 SimulatorHID (in backboardd) has registered its port and the touch settle time has
                                 passed, "pong hid=0" before. The boot watch, phones_list and the pool use it (core
                                 health.rs)
Touches are dropped (logged "touch dropped") while no SimulatorHID is registered and for SIMHID_TOUCH_SETTLE_MS
(default 5000) after a registration: SimulatorHID files a touchscreen only once backboardd's display is up, and an
event for a target it does not know yet is an uncaught exception that aborts backboardd ("Encountered HID event with
unexpected target 50"). Touch clients sending while backboardd restarted aborted each new one that way, until the phone
had no input. Keys and buttons still wait up to 10 s for a registration. A new SimulatorHID gets its digitizers before
any client's message.
  touch down|move|up <x> <y> [edge]   x, y normalized to the display (0..1, origin top left); edge (on down, kept
                                 for the whole touch): none|top|left|bottom|right, a touch that begins at that screen
                                 edge (system gestures: home indicator, Control/Notification Center)
  touch2 down|move|up <x1> <y1> <x2> <y2>   two fingers (pinch, two-finger pan): one hand event with two finger
                                 children, finger indexes 1 and 2 with their own identities
  @<screenID> <touch command>    the touch on another integrated display (iPhone Duo: @3 = the inner "LCD-1"; x, y
                                 normalized to that display's framebuffer as simfb publishes it)
  hinge <degrees> [ms]           devices with two integrated displays: the hinge angle, 0 folded (closed) .. 180 flat
  fold | unfold                  (open), moved there over <ms> (default 600) in 100 Hz reports; fold / unfold = hinge
                                 0 / 180. CoreMotion reads it from the hinge service (vendor page 0xff0c, usage 0x21)
                                 and SpringBoard's device pose picks the outer or inner display
  key down|up <usage> [page]     keyboard usage (page 7), e.g. 4 = 'a', 0x28 = return; another page's key on the
                                 keyboard service: key down 0x1ae 0x0c = the on-screen keyboard key (Consumer AL Keyboard
                                 Layout), Apple's Toggle Software Keyboard (UIKit flips its minimized keyboard while a
                                 hardware keyboard is connected; Consumer 0xb8 Eject did the same in Apple's simulator)
  hwkb connect|disconnect        Connect Hardware Keyboard, as CoreSimulator's -[SimDevice setHardwareKeyboardEnabled:
                                 keyboardType:error:]: CoreSimulatorBridge calls GraphicsServices'
                                 GSEventSetHardwareKeyboardAttachedWithCountryCodeAndType, i.e. the state of the darwin
                                 notification GSEventHardwareKeyboardAttached (bit 0 attached, country << 8, type << 16)
                                 + a post (Apple's iOS 27.2 simulator: 1 at boot, 0 after a disconnect). Disconnected,
                                 UIKit shows the software keyboard on every focus and keeps it up while keys type.
                                 Kept in <data>/hwkeyboard (connected | disconnected); a disconnect is applied again at
                                 the next boot (and 20 / 40 s later: backboardd attaches the keyboard as its service
                                 arrives). Apple's keyboard service is there from boot, as in Apple's simulator
  kbidle <seconds> | kbsettle <ms>   accepted and ignored (our old on-demand keyboard's; Apple's stays attached;
                                 the host no longer sends them)
  button home|lock|volup|voldown down|up
  button menu|tv|playpause|side|siri|action|wallet|select|back|mute down|up
                                 Apple's usages per platform (Inputs 2 table below)
  usage <page> <usage> down|up   any page / usage on the buttons service (for finding what a platform reads)
  wheel notch <dx> <dy> <nx> <ny> | wheel px <dx> <dy> <nx> <ny> <pw> <ph> | wheel end | wheel lift
                                 the mouse wheel / touchpad scroll over a viewer's screen, as the host gave it (a
                                 wheel's notches, or a touchpad's pixels over a picture of pw x ph; positive = the page
                                 scrolls down / right; nx ny the pointer, 0..1 like a touch; end: the touchpad's fingers
                                 left it; lift: let go now). The glue makes the gesture every viewer shares
                                 (host/indigohid/wheel.h): iPhone / iPad a finger dragging the content (40 pt a notch, a
                                 touchpad's pixels as on the picture), an iPad with its mouse and a Vision Pro the
                                 pointer's phased scroll, an Apple Watch the crown (SimulatorKit's crown message has no phase; 40 a notch, a touchpad's
                                 pixels one for one), an Apple TV an arrow key a notch (40 px of touchpad). The launcher,
                                 `x86sim serve`'s page sends it; a touch command lifts the wheel's finger
  crown <delta> [y]              Apple Watch: the Digital Crown turned by <delta> (IndigoHIDMessageForDigitalCrownEvent:
                                 the y axis only; positive = down). The crown service is Apple's: vendor page 0xff0b,
                                 usage 1, built in. Vision Pro: the same scroll event on its Dial service
                                 (GenericDesktop 0x37, as Apple's IndigoHIDMessageForDigitalDialEvent)
  button <name> down|up          Inputs 2: Apple's buttons per platform (table below)
  shake                          Device > Shake: the darwin notification com.apple.UIKit.SimulatorShake (UIKit sends
                                 a shake motion event to the key window's first responder)
  orientation [<name>|1..6]      the device orientation (portrait portraitUpsideDown landscapeLeft landscapeRight faceUp
  rotate left|right              faceDown), as Xcode's in-device dthidd sets it: BackBoardServices'
                                 BKSHIDServicesSetDeviceOrientationForAutomation; left = counterclockwise (portrait ->
                                 landscapeLeft -> portraitUpsideDown -> landscapeRight). iPhone and iPad only.
                                 The result goes to <data>/orientation. The framebuffer stays the panel's (landscape
                                 apps are drawn sideways in it, as in Apple's framebuffer; Simulator turns its window)
  biometric enroll|unenroll|match|nomatch [face|touch|optic]
                                 Face ID / Touch ID / Optic ID as SimulatorCoreDevicePlugin does them: enrollment =
                                 the state of com.apple.BiometricKit.enrollmentChanged (1 / 0) + a post; a presented
                                 face / finger / eyes = com.apple.BiometricKit_Sim.<pearl|fingerTouch|oyster>.<match|
                                 nomatch> (default: pearl + fingerTouch, oyster on a Vision Pro)
  gamepad <b> down|up | gamepad press <b> | gamepad stick left|right <x> <y> | gamepad state <16 values>
                                 the simulated game controller (b: up down left right a b x y l1 r1 l2 r2; sticks
                                 -1..1, y up): IndigoHIDMessageForGameControllerEvent, its value order
  pointer move <dx> <dy> | pointer at <nx> <ny> | pointer click | pointer button down|up | pointer scroll <dx> <dy> |
  pointer remove
                                 Vision Pro: its pointer. iPad: a mouse, added at the first pointer command as Apple's
                                 simulator adds one for pointer capture (IndigoHIDMessageToCreateMouseService: Generic-
                                 Desktop Mouse + Pointer, not built in; pointeruid draws iPadOS's pointer); points,
                                 moved in the interface's orientation (and sped up: one +300 went 450 points, 30 x 10
                                 went 305); "at" places it (the pointer message with the absolute option at +0xc, 0..1 of the
                                 screen as the interface is turned), exact, used by the launcher's pointer capture
                                 (Apple's capture sends relative moves and hides the Mac's cursor); scroll = one phased
                                 gesture (Began, 3 Changed,
                                 Ended), positive dy scrolls the page down; remove takes the mouse away
  trackpad on|off                iPad: Apple's trackpad device (Simulate Trackpad). Its gestures are not simulated: Apple's
                                 simulator takes them from the Mac's own trackpad events, and none built here (scroll,
                                 scale, rotation, dock-swipe events alone or with finger frames, also through Apple's
                                 Indigo trackpad message) moved anything in Apple's iPad simulator or here
  appswitcher                    iPhone / iPad: the home button pressed twice in quick succession (DeviceHub's App
                                 Switcher; SpringBoard counts the presses itself, also on Face ID models)
  standby show|hide              iPhone StandBy: state of com.apple.springboard.ambient.presentation + a post, as
                                 SimulatorCoreDevicePlugin; SpringBoard presents it when locked and in landscape. Its
                                 blurred widget backdrop comes from PosterBoard (posterboardservices, a non-launching
                                 endpoint: only while PosterBoard runs), i.e. with the "wallpaper" feature
  gesture doubletap|wristflick|<n>
                                 Apple Watch hand gestures: IndigoHIDMessageForWatchGesture (Apple's watchOS
                                 SimulatorHID hands it to WatchGestures' -[WAGSimulatorServerInterface handleGestureType:];
                                 watchgesturesd turns it into a GenericGesture event): 0 double tap (opens the Smart
                                 Stack), 1 wrist flick
```

The launcher turns an iPhone's or iPad's picture with the device orientation (<data>/orientation; landscapeLeft = the
framebuffer shown a quarter counterclockwise, landscapeRight clockwise, portraitUpsideDown upside down; flat keeps the
last turn), as Apple's Simulator turns its window, and maps touches back (hid::unrotate). Its iPad tool bar has a
pointer capture toggle: hover moves the iPad's pointer, a click clicks, the wheel scrolls.

Looked at, not added: Simulate Fall (DeviceHub sets the state of com.apple.sos.user-fell and posts it; states 0-3 sent
to an unpaired watch in Apple's simulator showed nothing); the Siri Remote's swipes (DeviceHub's remote goes through
Xcode's in-device dtuhidd, which synthesizes a whole Siri Remote with UniversalHID "FluidTouch" gesture reports;
Indigo touches with every swipe mask sent to Apple's remote digitizer moved no focus, so the launcher keeps wheel =
arrow keys); Apple's second iPhone digitizer (Built-In 0, another display's UUID: for an external display: x86Sim's
simfb has no second display there).

## Inputs 2: Apple's virtual HID services and buttons (Xcode 27, read 2026-11-15)

Listed with IOHIDEventSystemClientCopyServices in booted Xcode 27 simulators (iPhone 17 Pro iOS 27.2, Apple TV 4K
tvOS 27.2, Watch Series 11 watchOS 27.2, Vision Pro visionOS 27.2; `x86sim spawn <probe>` does the same here), with
SimulatorHID's own service map (SimHIDVirtualServiceManager):

| Apple's service | page/usage | properties | platforms | here |
|---|---|---|---|---|
| MainScreenButtonsService | 0x0b/1 (Telephony) | Built-In, Authenticated; iPhone: PressCountUsagePairs (0xc0040), tracking off; Vision Pro: tracking on, 2 s timeouts | iOS, watchOS, visionOS | Apple's |
| AppleTVRemote{Buttons,Digitizer,MotionLite}Service | 0x0c/1; 0x0d/5 + 0x0d/0xc; 0xff00/0x10 | VendorID 76, ProductID 614, one PhysicalDeviceUniqueID: "source:externalAccessory" | tvOS | Apple's (touch surface and motion not driven) |
| GamePadService "Gamepad" | 1/5 | PhysicalDeviceUniqueID SimulatedGamepad, GameControllerType 1 | iOS, tvOS, visionOS | Apple's |
| MainScreenDigitalCrownService | 0xff0b/1 | built in | watchOS | Apple's |
| DigitalDialService | 1/0x37 | Built-In | visionOS | Apple's |
| ProximitySensorService | 0xff00/8 | Built-In | iOS, visionOS | Apple's (never driven) |
| ExternalKeyboardService | 1/6 | press counts on iPhone / Vision Pro | all, at boot | Apple's (attached at boot) |
| ScreenTouchService.<display> | 0x0d/4 | DisplayIntegrated, displayUUID | iOS, watchOS, visionOS | Apple's, created by the glue |
| PalomaPose / SelectionStream / Manipulator | 0xff00/0x72, 0x71, 0x6f | Built-In | all | Apple's; look and pinch to the Manipulator (302) |
| Mouse (pointer capture) | 1/2 + 1/1 | not built in | iPad, on demand | Apple's, created at the first pointer command |
| Trackpad ("Simulate Trackpad") | 0x0d/0xc + 0xff00/1, 0xff00/0xc, 1/1, 1/2, 0x0d/5 | not built in | iPad, on demand | Apple's ("trackpad on"); gestures not driven |

The buttons Apple's simulator presses (Indigo button sources -> usages, backboardd's names; the same table on every
platform, what reacts differs):

| name here | usage | backboardd | iPhone | Watch | TV (Siri Remote) | Vision Pro |
|---|---|---|---|---|---|---|
| home | 0x0c/0x40 | Home | home | crown press | closes the app | crown press: Home View |
| lock / power | 0x0c/0x30 | Lock / Power | side button | sleep / wake | power (held: sleep) | |
| side | iPhone 0x0c/0x30, Watch 0x0c/0x95 | Side | = lock | side button: Control Center | | |
| volup / voldown | 0x0c/0xe9 / 0xea | VolumeIncrement / Decrement | volume HUD | | volume | |
| siri | 0x0c/0xcf; TV 0x0c/0x04 | VoiceCommand / Microphone | (no UI on Apple's either) | | Siri / Dictation | |
| action | iPhone 0x0b/0x2d, Watch 0xff01/0x200 | Action | Ring / Silent (hold) | Ultra's action button | | |
| wallet | 0x0c/0x1ba | DigitalWallet | (no destination) | (no destination) | | |
| select | 0x0c/0x80 | Select | | | click | |
| menu | TV: GenericDesktop 0x86; else 0x0c/0x46 | Menu | | | Back, one level | |
| tv / playpause / back / mute | 0x0c/0x60, 0xcd, 0x224, 0xe2 | TV / PlayOrPause / ACBack | | | | |

On an Apple TV the keyboard is the remote (tvOS turns hardware arrow keys into focus moves, return into select and
escape into back); the Siri Remote's own HID services (buttons, touch surface) are not there. Its buttons are consumer
usages on the buttons service, found by trying them in tvOS 27.2: 0x46 (Menu Escape) is Back, one level as the keyboard's
Escape (0x40, Menu, closes the app from any depth; 0x224 AC Back does nothing), 0x60 the TV button (PineBoard's home
from anywhere), 0xcd play / pause, 0xe2 mute. 0x223 (AC Home) also goes back one level. Holding 0x30 (power) puts the TV
to sleep, and nothing here wakes it again; the launcher does not offer it. On an Apple Watch 0x40 is the crown's
press (watch face / app grid) and a short 0x30 the side button (sleep / wake the screen); a crown step of ~120
scrolls a Settings list about one row: the watch's Settings moves in whole rows (60 pt) and lets go of a turn under ~100
(phased or not), so the wheel's 40 a notch takes three notches in one turn to move it a row, and a lone notch snaps back.
