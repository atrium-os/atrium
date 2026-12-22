//! Phosphor icon codepoints (regular weight) — the system glyph set
//! (visual-language §9), rendered through the text pipeline via
//! `font::ICONS`. Extracted from @phosphor-icons/web 2.1.1 (MIT; font
//! at `fonts/phosphor/`). Add codepoints as shell surfaces need them.

pub const CODE: char = '\u{e1bc}';
/// More (a toolbar's overflow).
pub const DOTS_THREE: char = '\u{e1fe}';
pub const TERMINAL_WINDOW: char = '\u{eae8}';
pub const FILES: char = '\u{e710}';
pub const COMPASS: char = '\u{e1c8}';
pub const STACK_SIMPLE: char = '\u{e468}';
pub const BELL: char = '\u{e0ce}';
pub const PLAY: char = '\u{e3d0}';
pub const PAUSE: char = '\u{e39e}';
pub const MUSIC_NOTE_SIMPLE: char = '\u{e33e}';
pub const LOCK_SIMPLE: char = '\u{e308}';
pub const PULSE: char = '\u{e000}';
pub const SUN: char = '\u{e472}';
pub const MOON: char = '\u{e330}';
pub const SPEAKER_SIMPLE_HIGH: char = '\u{e450}';
pub const SPEAKER_SIMPLE_X: char = '\u{e458}';
pub const SPEAKER_HIGH: char = '\u{e44a}';
pub const SPEAKER_X: char = '\u{e45c}';
pub const BROADCAST: char = '\u{e0f2}';
/// Network status (the bar, atrium-net.md §7.1).
pub const WIFI_HIGH: char = '\u{e4ea}';
pub const WIFI_MEDIUM: char = '\u{e4ee}';
pub const WIFI_LOW: char = '\u{e4ec}';
pub const WIFI_NONE: char = '\u{e4f0}';
pub const WIFI_SLASH: char = '\u{e4f2}';
pub const WIFI_X: char = '\u{e4f4}';
pub const PLUGS_CONNECTED: char = '\u{eb5a}';
pub const GLOBE_X: char = '\u{e286}';
pub const BATTERY_CHARGING: char = '\u{e0ba}';
pub const ARROWS_OUT_SIMPLE: char = '\u{e0a6}';
pub const TRAY_ARROW_DOWN: char = '\u{e010}';
pub const SIDEBAR_SIMPLE: char = '\u{ec24}';
pub const SEAL_CHECK: char = '\u{e606}';
pub const PROHIBIT: char = '\u{e3de}';
pub const PENCIL_SIMPLE: char = '\u{e3b4}';
pub const TRASH_SIMPLE: char = '\u{e4a8}';
pub const MAGNIFYING_GLASS: char = '\u{e30c}';
pub const CAMERA: char = '\u{e10e}';
pub const PLUS: char = '\u{e3d4}';
pub const X: char = '\u{e4f6}';
pub const MEGAPHONE_SIMPLE: char = '\u{e642}';
pub const CLIPBOARD: char = '\u{e196}';
pub const CHECK_CIRCLE: char = '\u{e184}';
pub const PACKAGE: char = '\u{e390}';
pub const FOLDER: char = '\u{e24a}';
pub const FOLDER_OPEN: char = '\u{e256}';
pub const PAINT_BRUSH_BROAD: char = '\u{e590}';
pub const GRAPH: char = '\u{eb58}';
pub const SQUARES_FOUR: char = '\u{e464}';
pub const HAMMER: char = '\u{e80e}';
pub const IMAGE: char = '\u{e2ca}';
pub const FILE_PDF: char = '\u{e702}';
pub const CLOCK: char = '\u{e19a}';
pub const SLIDERS: char = '\u{e432}';
pub const GAME_CONTROLLER: char = '\u{e26e}';
pub const USB: char = '\u{e956}';
pub const MONITOR: char = '\u{e32e}';
pub const BLUETOOTH: char = '\u{e0da}';
pub const BLUETOOTH_SLASH: char = '\u{e0de}';
pub const EJECT: char = '\u{e212}';
pub const CARET_DOWN: char = '\u{e136}';
pub const CARET_RIGHT: char = '\u{e13a}';
/// Personas (Settings' Personas page).
pub const USERS: char = '\u{e4d6}';
// Developer tools (Artifex, dev-tools.md §3.5).
pub const FILE: char = '\u{e230}';
pub const FILE_TEXT: char = '\u{e23a}';
pub const FLASK: char = '\u{e79e}';
pub const BUG: char = '\u{e5f4}';
pub const LIGHTNING: char = '\u{e2de}';
pub const GIT_BRANCH: char = '\u{e278}';
pub const PUZZLE_PIECE: char = '\u{e596}';
pub const SHIELD_CHECK: char = '\u{e40c}';
pub const WARNING: char = '\u{e4e0}';
pub const WARNING_OCTAGON: char = '\u{e4e4}';
pub const GEAR: char = '\u{e270}';
pub const ARROW_CLOCKWISE: char = '\u{e036}';
pub const GLOBE: char = '\u{e288}';
pub const KEY: char = '\u{e2d6}';

// Officina & general desktop chrome (docs/spec/officina-ui.md §4.1).
// File, clipboard & history.
pub const FLOPPY_DISK: char = '\u{e248}';
pub const FILE_PLUS: char = '\u{e236}';
pub const EXPORT: char = '\u{eaf0}';
pub const PRINTER: char = '\u{e3dc}';
pub const ARROW_COUNTER_CLOCKWISE: char = '\u{e038}';
pub const ARROW_U_UP_LEFT: char = '\u{e08a}';
pub const ARROW_U_UP_RIGHT: char = '\u{e08c}';
pub const SCISSORS: char = '\u{eae0}';
pub const COPY: char = '\u{e1ca}';
pub const CLIPBOARD_TEXT: char = '\u{e198}';
pub const PAINT_ROLLER: char = '\u{e6f4}';
pub const ERASER: char = '\u{e21e}';
/// Delete the character before (a calculator's Back key).
pub const BACKSPACE: char = '\u{e0ae}';
pub const DOWNLOAD_SIMPLE: char = '\u{e20c}';
pub const UPLOAD_SIMPLE: char = '\u{e4c0}';
pub const CLOCK_COUNTER_CLOCKWISE: char = '\u{e1a0}';

// Text & paragraph formatting.
pub const TEXT_B: char = '\u{e5be}';
pub const TEXT_ITALIC: char = '\u{e5c0}';
pub const TEXT_UNDERLINE: char = '\u{e5c4}';
pub const TEXT_STRIKETHROUGH: char = '\u{e5c2}';
pub const TEXT_SUBSCRIPT: char = '\u{ec98}';
pub const TEXT_SUPERSCRIPT: char = '\u{ec9a}';
pub const TEXT_AA: char = '\u{e6ee}';
pub const TEXT_A_UNDERLINE: char = '\u{ed34}';
pub const HIGHLIGHTER: char = '\u{ec76}';
pub const TEXT_ALIGN_LEFT: char = '\u{e484}';
pub const TEXT_ALIGN_CENTER: char = '\u{e480}';
pub const TEXT_ALIGN_RIGHT: char = '\u{e486}';
pub const TEXT_ALIGN_JUSTIFY: char = '\u{e482}';
pub const LIST_BULLETS: char = '\u{e2f2}';
pub const LIST_NUMBERS: char = '\u{e2f6}';
pub const LIST_DASHES: char = '\u{e2f4}';
pub const TEXT_INDENT: char = '\u{ea1e}';
pub const TEXT_OUTDENT: char = '\u{ea1c}';
pub const TEXT_T: char = '\u{e48a}';
pub const TEXT_COLUMNS: char = '\u{ec96}';
pub const PARAGRAPH: char = '\u{e960}';
pub const TEXT_H_ONE: char = '\u{e6bc}';
pub const TEXT_H_TWO: char = '\u{e6be}';
pub const TEXT_H_THREE: char = '\u{e6c0}';
pub const ARROWS_VERTICAL: char = '\u{eb04}';
pub const ARROWS_HORIZONTAL: char = '\u{eb06}';

// Color & fill.
pub const PAINT_BUCKET: char = '\u{e392}';
pub const DROP: char = '\u{e210}';
pub const EYEDROPPER: char = '\u{e568}';
pub const PALETTE: char = '\u{e6c8}';
pub const SWATCHES: char = '\u{e5b8}';

// Sheets, tables & data.
pub const TABLE: char = '\u{e476}';
pub const CURRENCY_DOLLAR: char = '\u{e550}';
pub const PERCENT: char = '\u{e3b6}';
pub const HASH: char = '\u{e2a2}';
pub const FUNCTION: char = '\u{ebe4}';
pub const SIGMA: char = '\u{eab8}';
pub const MATH_OPERATIONS: char = '\u{e31e}';
pub const SORT_ASCENDING: char = '\u{e444}';
pub const SORT_DESCENDING: char = '\u{e446}';
pub const FUNNEL: char = '\u{e266}';
pub const GRID_FOUR: char = '\u{e296}';
pub const GRID_NINE: char = '\u{ec8c}';
pub const ROWS: char = '\u{e5a2}';
pub const COLUMNS: char = '\u{e546}';
pub const ARROWS_MERGE: char = '\u{ed3e}';
pub const ARROWS_SPLIT: char = '\u{ed3c}';
pub const SQUARE_SPLIT_HORIZONTAL: char = '\u{e870}';
pub const SQUARE_SPLIT_VERTICAL: char = '\u{e874}';
pub const CHART_BAR: char = '\u{e150}';
pub const CHART_LINE: char = '\u{e154}';
pub const CHART_PIE: char = '\u{e158}';
pub const CHART_SCATTER: char = '\u{eaac}';
pub const CHECK_SQUARE: char = '\u{e186}';
pub const SNOWFLAKE: char = '\u{e5aa}';
pub const LOCK_KEY: char = '\u{e2fe}';
pub const LOCK_SIMPLE_OPEN: char = '\u{e30a}';

// Shapes, drawing & connectors.
pub const CURSOR: char = '\u{e1dc}';
pub const LINE_SEGMENT: char = '\u{e6d2}';
pub const FLOW_ARROW: char = '\u{e6ec}';
pub const SHARE_NETWORK: char = '\u{e408}';
pub const PEN_NIB: char = '\u{e3ac}';
pub const BEZIER_CURVE: char = '\u{eb00}';
pub const RULER: char = '\u{e6b8}';
pub const POLYGON: char = '\u{e6d0}';
pub const VECTOR_TWO: char = '\u{ee64}';
pub const RECTANGLE: char = '\u{e3f0}';
pub const CIRCLE: char = '\u{e18a}';
pub const DIAMOND: char = '\u{e1ec}';
pub const TRIANGLE: char = '\u{e4b0}';
pub const SHAPES: char = '\u{ec5e}';
pub const TEXTBOX: char = '\u{eb0a}';

// Arrange, align, boolean ops & layers.
pub const ALIGN_LEFT: char = '\u{e50e}';
pub const ALIGN_CENTER_HORIZONTAL: char = '\u{e50a}';
pub const ALIGN_RIGHT: char = '\u{e510}';
pub const ALIGN_TOP: char = '\u{e512}';
pub const ALIGN_CENTER_VERTICAL: char = '\u{e50c}';
pub const ALIGN_BOTTOM: char = '\u{e506}';
pub const ARROWS_OUT_LINE_HORIZONTAL: char = '\u{e534}';
pub const ARROWS_OUT_LINE_VERTICAL: char = '\u{e536}';
pub const SELECTION: char = '\u{e69a}';
pub const SELECTION_PLUS: char = '\u{e69c}';
pub const SELECTION_SLASH: char = '\u{e69e}';
pub const SELECTION_FOREGROUND: char = '\u{eaf6}';
pub const SELECTION_BACKGROUND: char = '\u{eaf8}';
pub const UNITE: char = '\u{e87e}';
pub const SUBTRACT: char = '\u{ebd6}';
pub const INTERSECT: char = '\u{e2d2}';
pub const EXCLUDE: char = '\u{e882}';
pub const STACK: char = '\u{e466}';
pub const FLIP_HORIZONTAL: char = '\u{ed6a}';
pub const FLIP_VERTICAL: char = '\u{ed6c}';
pub const ARROWS_CLOCKWISE: char = '\u{e094}';

// Slides, review, view & chrome.
pub const SLIDESHOW: char = '\u{ed32}';
pub const PRESENTATION_CHART: char = '\u{e656}';
pub const MAGIC_WAND: char = '\u{e6b6}';
pub const SPARKLE: char = '\u{e6a2}';
pub const EYE: char = '\u{e220}';
pub const EYE_SLASH: char = '\u{e224}';
pub const MAGNET: char = '\u{e680}';
pub const MAP_TRIFOLD: char = '\u{e31a}';
pub const CHAT_TEXT: char = '\u{e17a}';
pub const LINK: char = '\u{e2e2}';
pub const BOOKMARK_SIMPLE: char = '\u{e0ea}';
pub const NOTE_PENCIL: char = '\u{e34c}';
pub const GIT_DIFF: char = '\u{e27c}';
pub const BOOK_OPEN: char = '\u{e0e6}';
pub const QUESTION: char = '\u{e3e8}';
pub const INFO: char = '\u{e2ce}';

// Navigation, zoom & controls.
pub const CARET_UP: char = '\u{e13c}';
pub const CARET_LEFT: char = '\u{e138}';
pub const MINUS: char = '\u{e32a}';
pub const CHECK: char = '\u{e182}';
pub const CORNERS_OUT: char = '\u{e1d0}';
pub const CORNERS_IN: char = '\u{e1ce}';
pub const ARROWS_IN_SIMPLE: char = '\u{e09e}';
pub const MAGNIFYING_GLASS_PLUS: char = '\u{e310}';
pub const MAGNIFYING_GLASS_MINUS: char = '\u{e30e}';
pub const DOTS_THREE_VERTICAL: char = '\u{e208}';
pub const SLIDERS_HORIZONTAL: char = '\u{e434}';
pub const ARROW_UP: char = '\u{e08e}';
pub const ARROW_DOWN: char = '\u{e03e}';
pub const ARROW_LEFT: char = '\u{e058}';
pub const ARROW_RIGHT: char = '\u{e06c}';

// Desktop apps (Mail, Calendar, Files, Media Player, PDF Viewer, Settings).
// Mail & messaging.
pub const ENVELOPE: char = '\u{e214}';
pub const ENVELOPE_OPEN: char = '\u{e216}';
pub const ENVELOPE_SIMPLE: char = '\u{e218}';
pub const ENVELOPE_SIMPLE_OPEN: char = '\u{e21a}';
pub const TRAY: char = '\u{e4aa}';
pub const TRAY_ARROW_UP: char = '\u{ee52}';
pub const PAPER_PLANE: char = '\u{e394}';
pub const PAPER_PLANE_RIGHT: char = '\u{e396}';
pub const PAPER_PLANE_TILT: char = '\u{e398}';
pub const ARCHIVE: char = '\u{e00c}';
pub const STAR: char = '\u{e46a}';
pub const FLAG: char = '\u{e244}';
pub const PAPERCLIP: char = '\u{e39a}';
pub const ARROW_BEND_UP_LEFT: char = '\u{e024}';
pub const ARROW_BEND_DOUBLE_UP_LEFT: char = '\u{e03a}';
pub const ARROW_BEND_UP_RIGHT: char = '\u{e026}';
pub const FUNNEL_SIMPLE: char = '\u{e268}';
pub const CHATS: char = '\u{e17c}';
pub const CLOCK_COUNTDOWN: char = '\u{ed2c}';
pub const SHIELD_WARNING: char = '\u{e412}';
pub const LIST: char = '\u{e2f0}';
pub const TAG: char = '\u{e478}';

// Calendar & scheduling.
pub const CALENDAR: char = '\u{e108}';
pub const CALENDAR_BLANK: char = '\u{e10a}';
pub const CALENDAR_DOTS: char = '\u{e7b4}';
pub const CALENDAR_PLUS: char = '\u{e714}';
pub const CALENDAR_CHECK: char = '\u{e712}';
pub const CALENDAR_X: char = '\u{e10c}';
pub const REPEAT: char = '\u{e3f6}';
pub const BELL_RINGING: char = '\u{e5e8}';
pub const BELL_SLASH: char = '\u{e0d4}';
pub const MAP_PIN: char = '\u{e316}';

// Files, drives & sharing.
pub const HARD_DRIVE: char = '\u{e29e}';
pub const HARD_DRIVES: char = '\u{e2a0}';
pub const HOUSE: char = '\u{e2c2}';
pub const HOUSE_SIMPLE: char = '\u{e2c6}';
pub const FOLDER_PLUS: char = '\u{e258}';
pub const FOLDER_SIMPLE: char = '\u{e25a}';
pub const CLOUD: char = '\u{e1aa}';
pub const DESKTOP: char = '\u{e560}';
pub const FILM_STRIP: char = '\u{e792}';
pub const PRESENTATION: char = '\u{e654}';
pub const SIDEBAR: char = '\u{eab6}';
pub const SHARE: char = '\u{e406}';
pub const SHARE_FAT: char = '\u{ed52}';
pub const FILE_ARROW_DOWN: char = '\u{e232}';
pub const FILE_ARROW_UP: char = '\u{e61e}';
pub const TRASH: char = '\u{e4a6}';

// Media playback & controls.
pub const STOP: char = '\u{e46c}';
pub const SKIP_BACK: char = '\u{e5a4}';
pub const SKIP_FORWARD: char = '\u{e5a6}';
pub const REWIND: char = '\u{e6a8}';
pub const FAST_FORWARD: char = '\u{e6a6}';
pub const SPEAKER_LOW: char = '\u{e44c}';
pub const SPEAKER_NONE: char = '\u{e44e}';
pub const SPEAKER_SIMPLE_LOW: char = '\u{e452}';
pub const SPEAKER_SIMPLE_NONE: char = '\u{e454}';
pub const SUBTITLES: char = '\u{e1a8}';
pub const CLOSED_CAPTIONING: char = '\u{e1a4}';
pub const PICTURE_IN_PICTURE: char = '\u{e64c}';
pub const ARROWS_OUT: char = '\u{e0a2}';
pub const ARROWS_IN: char = '\u{e09a}';
pub const GAUGE: char = '\u{e628}';
pub const REPEAT_ONCE: char = '\u{e3f8}';
pub const SHUFFLE: char = '\u{e422}';
pub const PLAYLIST: char = '\u{e6aa}';

// PDF viewer & security.
pub const BOOKMARK: char = '\u{e0e8}';
pub const FRAME_CORNERS: char = '\u{e626}';
pub const LOCK: char = '\u{e2fa}';
pub const SHIELD: char = '\u{e40a}';

// System, browser & power apps (Settings, Navigator, Workspaces, Artifex).
pub const USER: char = '\u{e4c2}';
pub const USER_CIRCLE: char = '\u{e4c4}';
pub const SIGN_OUT: char = '\u{e42a}';
pub const ARROW_SQUARE_OUT: char = '\u{e5de}';
pub const PASSWORD: char = '\u{e752}';
pub const APP_WINDOW: char = '\u{e5da}';
pub const PUSH_PIN: char = '\u{e3e2}';
pub const PUSH_PIN_SLASH: char = '\u{e3e4}';
pub const COOKIE: char = '\u{e6ca}';
pub const CPU: char = '\u{e610}';
pub const WRENCH: char = '\u{e5d4}';
pub const TERMINAL: char = '\u{e47e}';
pub const DOWNLOAD: char = '\u{e20a}';
pub const CLOUD_ARROW_DOWN: char = '\u{e1ac}';
pub const CUBE: char = '\u{e1da}';
pub const SHIELD_SLASH: char = '\u{e410}';
pub const SIGN_IN: char = '\u{e428}';
pub const DEVICES: char = '\u{eba4}';
pub const FINGERPRINT: char = '\u{e23e}';
pub const COMMAND: char = '\u{e1c4}';
pub const SQUARE: char = '\u{e45e}';
pub const CERTIFICATE: char = '\u{e766}';

// Conditor installer & OOBE wizard icons (docs/spec/conditor.md §7.4).
pub const KEYBOARD: char = '\u{e2d8}';
pub const MOUSE_SIMPLE: char = '\u{e644}';
pub const POWER: char = '\u{e3da}';
pub const BATTERY_HIGH: char = '\u{e0c2}';
pub const DISC: char = '\u{e564}';

/// Every Phosphor Regular icon exported by this module, verified by unit tests
/// against `fonts/phosphor/Phosphor.ttf`'s `cmap` table.
pub const ALL: &[(&str, char)] = &[
    ("CODE", CODE),
    ("DOTS_THREE", DOTS_THREE),
    ("TERMINAL_WINDOW", TERMINAL_WINDOW),
    ("FILES", FILES),
    ("COMPASS", COMPASS),
    ("STACK_SIMPLE", STACK_SIMPLE),
    ("BELL", BELL),
    ("PLAY", PLAY),
    ("PAUSE", PAUSE),
    ("MUSIC_NOTE_SIMPLE", MUSIC_NOTE_SIMPLE),
    ("LOCK_SIMPLE", LOCK_SIMPLE),
    ("PULSE", PULSE),
    ("SUN", SUN),
    ("MOON", MOON),
    ("SPEAKER_SIMPLE_HIGH", SPEAKER_SIMPLE_HIGH),
    ("SPEAKER_SIMPLE_X", SPEAKER_SIMPLE_X),
    ("SPEAKER_HIGH", SPEAKER_HIGH),
    ("SPEAKER_X", SPEAKER_X),
    ("BROADCAST", BROADCAST),
    ("WIFI_HIGH", WIFI_HIGH),
    ("WIFI_MEDIUM", WIFI_MEDIUM),
    ("WIFI_LOW", WIFI_LOW),
    ("WIFI_NONE", WIFI_NONE),
    ("WIFI_SLASH", WIFI_SLASH),
    ("WIFI_X", WIFI_X),
    ("PLUGS_CONNECTED", PLUGS_CONNECTED),
    ("GLOBE_X", GLOBE_X),
    ("BATTERY_CHARGING", BATTERY_CHARGING),
    ("ARROWS_OUT_SIMPLE", ARROWS_OUT_SIMPLE),
    ("TRAY_ARROW_DOWN", TRAY_ARROW_DOWN),
    ("SIDEBAR_SIMPLE", SIDEBAR_SIMPLE),
    ("SEAL_CHECK", SEAL_CHECK),
    ("PROHIBIT", PROHIBIT),
    ("PENCIL_SIMPLE", PENCIL_SIMPLE),
    ("TRASH_SIMPLE", TRASH_SIMPLE),
    ("MAGNIFYING_GLASS", MAGNIFYING_GLASS),
    ("CAMERA", CAMERA),
    ("PLUS", PLUS),
    ("X", X),
    ("MEGAPHONE_SIMPLE", MEGAPHONE_SIMPLE),
    ("CLIPBOARD", CLIPBOARD),
    ("CHECK_CIRCLE", CHECK_CIRCLE),
    ("PACKAGE", PACKAGE),
    ("FOLDER", FOLDER),
    ("FOLDER_OPEN", FOLDER_OPEN),
    ("PAINT_BRUSH_BROAD", PAINT_BRUSH_BROAD),
    ("GRAPH", GRAPH),
    ("SQUARES_FOUR", SQUARES_FOUR),
    ("HAMMER", HAMMER),
    ("IMAGE", IMAGE),
    ("FILE_PDF", FILE_PDF),
    ("CLOCK", CLOCK),
    ("SLIDERS", SLIDERS),
    ("GAME_CONTROLLER", GAME_CONTROLLER),
    ("USB", USB),
    ("MONITOR", MONITOR),
    ("BLUETOOTH", BLUETOOTH),
    ("BLUETOOTH_SLASH", BLUETOOTH_SLASH),
    ("EJECT", EJECT),
    ("CARET_DOWN", CARET_DOWN),
    ("CARET_RIGHT", CARET_RIGHT),
    ("USERS", USERS),
    ("FILE", FILE),
    ("FILE_TEXT", FILE_TEXT),
    ("FLASK", FLASK),
    ("BUG", BUG),
    ("LIGHTNING", LIGHTNING),
    ("GIT_BRANCH", GIT_BRANCH),
    ("PUZZLE_PIECE", PUZZLE_PIECE),
    ("SHIELD_CHECK", SHIELD_CHECK),
    ("WARNING", WARNING),
    ("WARNING_OCTAGON", WARNING_OCTAGON),
    ("GEAR", GEAR),
    ("ARROW_CLOCKWISE", ARROW_CLOCKWISE),
    ("GLOBE", GLOBE),
    ("KEY", KEY),
    ("FLOPPY_DISK", FLOPPY_DISK),
    ("FILE_PLUS", FILE_PLUS),
    ("EXPORT", EXPORT),
    ("PRINTER", PRINTER),
    ("ARROW_COUNTER_CLOCKWISE", ARROW_COUNTER_CLOCKWISE),
    ("ARROW_U_UP_LEFT", ARROW_U_UP_LEFT),
    ("ARROW_U_UP_RIGHT", ARROW_U_UP_RIGHT),
    ("SCISSORS", SCISSORS),
    ("COPY", COPY),
    ("CLIPBOARD_TEXT", CLIPBOARD_TEXT),
    ("PAINT_ROLLER", PAINT_ROLLER),
    ("ERASER", ERASER),
    ("BACKSPACE", BACKSPACE),
    ("DOWNLOAD_SIMPLE", DOWNLOAD_SIMPLE),
    ("UPLOAD_SIMPLE", UPLOAD_SIMPLE),
    ("CLOCK_COUNTER_CLOCKWISE", CLOCK_COUNTER_CLOCKWISE),
    ("TEXT_B", TEXT_B),
    ("TEXT_ITALIC", TEXT_ITALIC),
    ("TEXT_UNDERLINE", TEXT_UNDERLINE),
    ("TEXT_STRIKETHROUGH", TEXT_STRIKETHROUGH),
    ("TEXT_SUBSCRIPT", TEXT_SUBSCRIPT),
    ("TEXT_SUPERSCRIPT", TEXT_SUPERSCRIPT),
    ("TEXT_AA", TEXT_AA),
    ("TEXT_A_UNDERLINE", TEXT_A_UNDERLINE),
    ("HIGHLIGHTER", HIGHLIGHTER),
    ("TEXT_ALIGN_LEFT", TEXT_ALIGN_LEFT),
    ("TEXT_ALIGN_CENTER", TEXT_ALIGN_CENTER),
    ("TEXT_ALIGN_RIGHT", TEXT_ALIGN_RIGHT),
    ("TEXT_ALIGN_JUSTIFY", TEXT_ALIGN_JUSTIFY),
    ("LIST_BULLETS", LIST_BULLETS),
    ("LIST_NUMBERS", LIST_NUMBERS),
    ("LIST_DASHES", LIST_DASHES),
    ("TEXT_INDENT", TEXT_INDENT),
    ("TEXT_OUTDENT", TEXT_OUTDENT),
    ("TEXT_T", TEXT_T),
    ("TEXT_COLUMNS", TEXT_COLUMNS),
    ("PARAGRAPH", PARAGRAPH),
    ("TEXT_H_ONE", TEXT_H_ONE),
    ("TEXT_H_TWO", TEXT_H_TWO),
    ("TEXT_H_THREE", TEXT_H_THREE),
    ("ARROWS_VERTICAL", ARROWS_VERTICAL),
    ("ARROWS_HORIZONTAL", ARROWS_HORIZONTAL),
    ("PAINT_BUCKET", PAINT_BUCKET),
    ("DROP", DROP),
    ("EYEDROPPER", EYEDROPPER),
    ("PALETTE", PALETTE),
    ("SWATCHES", SWATCHES),
    ("TABLE", TABLE),
    ("CURRENCY_DOLLAR", CURRENCY_DOLLAR),
    ("PERCENT", PERCENT),
    ("HASH", HASH),
    ("FUNCTION", FUNCTION),
    ("SIGMA", SIGMA),
    ("MATH_OPERATIONS", MATH_OPERATIONS),
    ("SORT_ASCENDING", SORT_ASCENDING),
    ("SORT_DESCENDING", SORT_DESCENDING),
    ("FUNNEL", FUNNEL),
    ("GRID_FOUR", GRID_FOUR),
    ("GRID_NINE", GRID_NINE),
    ("ROWS", ROWS),
    ("COLUMNS", COLUMNS),
    ("ARROWS_MERGE", ARROWS_MERGE),
    ("ARROWS_SPLIT", ARROWS_SPLIT),
    ("SQUARE_SPLIT_HORIZONTAL", SQUARE_SPLIT_HORIZONTAL),
    ("SQUARE_SPLIT_VERTICAL", SQUARE_SPLIT_VERTICAL),
    ("CHART_BAR", CHART_BAR),
    ("CHART_LINE", CHART_LINE),
    ("CHART_PIE", CHART_PIE),
    ("CHART_SCATTER", CHART_SCATTER),
    ("CHECK_SQUARE", CHECK_SQUARE),
    ("SNOWFLAKE", SNOWFLAKE),
    ("LOCK_KEY", LOCK_KEY),
    ("LOCK_SIMPLE_OPEN", LOCK_SIMPLE_OPEN),
    ("CURSOR", CURSOR),
    ("LINE_SEGMENT", LINE_SEGMENT),
    ("FLOW_ARROW", FLOW_ARROW),
    ("SHARE_NETWORK", SHARE_NETWORK),
    ("PEN_NIB", PEN_NIB),
    ("BEZIER_CURVE", BEZIER_CURVE),
    ("RULER", RULER),
    ("POLYGON", POLYGON),
    ("VECTOR_TWO", VECTOR_TWO),
    ("RECTANGLE", RECTANGLE),
    ("CIRCLE", CIRCLE),
    ("DIAMOND", DIAMOND),
    ("TRIANGLE", TRIANGLE),
    ("SHAPES", SHAPES),
    ("TEXTBOX", TEXTBOX),
    ("ALIGN_LEFT", ALIGN_LEFT),
    ("ALIGN_CENTER_HORIZONTAL", ALIGN_CENTER_HORIZONTAL),
    ("ALIGN_RIGHT", ALIGN_RIGHT),
    ("ALIGN_TOP", ALIGN_TOP),
    ("ALIGN_CENTER_VERTICAL", ALIGN_CENTER_VERTICAL),
    ("ALIGN_BOTTOM", ALIGN_BOTTOM),
    ("ARROWS_OUT_LINE_HORIZONTAL", ARROWS_OUT_LINE_HORIZONTAL),
    ("ARROWS_OUT_LINE_VERTICAL", ARROWS_OUT_LINE_VERTICAL),
    ("SELECTION", SELECTION),
    ("SELECTION_PLUS", SELECTION_PLUS),
    ("SELECTION_SLASH", SELECTION_SLASH),
    ("SELECTION_FOREGROUND", SELECTION_FOREGROUND),
    ("SELECTION_BACKGROUND", SELECTION_BACKGROUND),
    ("UNITE", UNITE),
    ("SUBTRACT", SUBTRACT),
    ("INTERSECT", INTERSECT),
    ("EXCLUDE", EXCLUDE),
    ("STACK", STACK),
    ("FLIP_HORIZONTAL", FLIP_HORIZONTAL),
    ("FLIP_VERTICAL", FLIP_VERTICAL),
    ("ARROWS_CLOCKWISE", ARROWS_CLOCKWISE),
    ("SLIDESHOW", SLIDESHOW),
    ("PRESENTATION_CHART", PRESENTATION_CHART),
    ("MAGIC_WAND", MAGIC_WAND),
    ("SPARKLE", SPARKLE),
    ("EYE", EYE),
    ("EYE_SLASH", EYE_SLASH),
    ("MAGNET", MAGNET),
    ("MAP_TRIFOLD", MAP_TRIFOLD),
    ("CHAT_TEXT", CHAT_TEXT),
    ("LINK", LINK),
    ("BOOKMARK_SIMPLE", BOOKMARK_SIMPLE),
    ("NOTE_PENCIL", NOTE_PENCIL),
    ("GIT_DIFF", GIT_DIFF),
    ("BOOK_OPEN", BOOK_OPEN),
    ("QUESTION", QUESTION),
    ("INFO", INFO),
    ("CARET_UP", CARET_UP),
    ("CARET_LEFT", CARET_LEFT),
    ("MINUS", MINUS),
    ("CHECK", CHECK),
    ("CORNERS_OUT", CORNERS_OUT),
    ("CORNERS_IN", CORNERS_IN),
    ("ARROWS_IN_SIMPLE", ARROWS_IN_SIMPLE),
    ("MAGNIFYING_GLASS_PLUS", MAGNIFYING_GLASS_PLUS),
    ("MAGNIFYING_GLASS_MINUS", MAGNIFYING_GLASS_MINUS),
    ("DOTS_THREE_VERTICAL", DOTS_THREE_VERTICAL),
    ("SLIDERS_HORIZONTAL", SLIDERS_HORIZONTAL),
    ("ARROW_UP", ARROW_UP),
    ("ARROW_DOWN", ARROW_DOWN),
    ("ARROW_LEFT", ARROW_LEFT),
    ("ARROW_RIGHT", ARROW_RIGHT),
    ("ENVELOPE", ENVELOPE),
    ("ENVELOPE_OPEN", ENVELOPE_OPEN),
    ("ENVELOPE_SIMPLE", ENVELOPE_SIMPLE),
    ("ENVELOPE_SIMPLE_OPEN", ENVELOPE_SIMPLE_OPEN),
    ("TRAY", TRAY),
    ("TRAY_ARROW_UP", TRAY_ARROW_UP),
    ("PAPER_PLANE", PAPER_PLANE),
    ("PAPER_PLANE_RIGHT", PAPER_PLANE_RIGHT),
    ("PAPER_PLANE_TILT", PAPER_PLANE_TILT),
    ("ARCHIVE", ARCHIVE),
    ("STAR", STAR),
    ("FLAG", FLAG),
    ("PAPERCLIP", PAPERCLIP),
    ("ARROW_BEND_UP_LEFT", ARROW_BEND_UP_LEFT),
    ("ARROW_BEND_DOUBLE_UP_LEFT", ARROW_BEND_DOUBLE_UP_LEFT),
    ("ARROW_BEND_UP_RIGHT", ARROW_BEND_UP_RIGHT),
    ("FUNNEL_SIMPLE", FUNNEL_SIMPLE),
    ("CHATS", CHATS),
    ("CLOCK_COUNTDOWN", CLOCK_COUNTDOWN),
    ("SHIELD_WARNING", SHIELD_WARNING),
    ("LIST", LIST),
    ("TAG", TAG),
    ("CALENDAR", CALENDAR),
    ("CALENDAR_BLANK", CALENDAR_BLANK),
    ("CALENDAR_DOTS", CALENDAR_DOTS),
    ("CALENDAR_PLUS", CALENDAR_PLUS),
    ("CALENDAR_CHECK", CALENDAR_CHECK),
    ("CALENDAR_X", CALENDAR_X),
    ("REPEAT", REPEAT),
    ("BELL_RINGING", BELL_RINGING),
    ("BELL_SLASH", BELL_SLASH),
    ("MAP_PIN", MAP_PIN),
    ("HARD_DRIVE", HARD_DRIVE),
    ("HARD_DRIVES", HARD_DRIVES),
    ("HOUSE", HOUSE),
    ("HOUSE_SIMPLE", HOUSE_SIMPLE),
    ("FOLDER_PLUS", FOLDER_PLUS),
    ("FOLDER_SIMPLE", FOLDER_SIMPLE),
    ("CLOUD", CLOUD),
    ("DESKTOP", DESKTOP),
    ("FILM_STRIP", FILM_STRIP),
    ("PRESENTATION", PRESENTATION),
    ("SIDEBAR", SIDEBAR),
    ("SHARE", SHARE),
    ("SHARE_FAT", SHARE_FAT),
    ("FILE_ARROW_DOWN", FILE_ARROW_DOWN),
    ("FILE_ARROW_UP", FILE_ARROW_UP),
    ("TRASH", TRASH),
    ("STOP", STOP),
    ("SKIP_BACK", SKIP_BACK),
    ("SKIP_FORWARD", SKIP_FORWARD),
    ("REWIND", REWIND),
    ("FAST_FORWARD", FAST_FORWARD),
    ("SPEAKER_LOW", SPEAKER_LOW),
    ("SPEAKER_NONE", SPEAKER_NONE),
    ("SPEAKER_SIMPLE_LOW", SPEAKER_SIMPLE_LOW),
    ("SPEAKER_SIMPLE_NONE", SPEAKER_SIMPLE_NONE),
    ("SUBTITLES", SUBTITLES),
    ("CLOSED_CAPTIONING", CLOSED_CAPTIONING),
    ("PICTURE_IN_PICTURE", PICTURE_IN_PICTURE),
    ("ARROWS_OUT", ARROWS_OUT),
    ("ARROWS_IN", ARROWS_IN),
    ("GAUGE", GAUGE),
    ("REPEAT_ONCE", REPEAT_ONCE),
    ("SHUFFLE", SHUFFLE),
    ("PLAYLIST", PLAYLIST),
    ("BOOKMARK", BOOKMARK),
    ("FRAME_CORNERS", FRAME_CORNERS),
    ("LOCK", LOCK),
    ("SHIELD", SHIELD),
    ("USER", USER),
    ("USER_CIRCLE", USER_CIRCLE),
    ("SIGN_OUT", SIGN_OUT),
    ("ARROW_SQUARE_OUT", ARROW_SQUARE_OUT),
    ("PASSWORD", PASSWORD),
    ("APP_WINDOW", APP_WINDOW),
    ("PUSH_PIN", PUSH_PIN),
    ("PUSH_PIN_SLASH", PUSH_PIN_SLASH),
    ("COOKIE", COOKIE),
    ("CPU", CPU),
    ("WRENCH", WRENCH),
    ("TERMINAL", TERMINAL),
    ("DOWNLOAD", DOWNLOAD),
    ("CLOUD_ARROW_DOWN", CLOUD_ARROW_DOWN),
    ("CUBE", CUBE),
    ("SHIELD_SLASH", SHIELD_SLASH),
    ("SIGN_IN", SIGN_IN),
    ("DEVICES", DEVICES),
    ("FINGERPRINT", FINGERPRINT),
    ("COMMAND", COMMAND),
    ("SQUARE", SQUARE),
    ("CERTIFICATE", CERTIFICATE),
    ("KEYBOARD", KEYBOARD),
    ("MOUSE_SIMPLE", MOUSE_SIMPLE),
    ("POWER", POWER),
    ("BATTERY_HIGH", BATTERY_HIGH),
    ("DISC", DISC),
];

#[cfg(test)]
mod tests {
    use super::ALL;
    use std::collections::HashMap;
    use std::path::Path;

    #[test]
    fn all_icons_exist_in_phosphor_ttf_cmap_without_duplicates() {
        let font_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fonts/phosphor/Phosphor.ttf");
        let bytes = std::fs::read(&font_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", font_path.display()));
        let font = swash::FontRef::from_index(&bytes, 0)
            .expect("Phosphor.ttf must parse as a valid font");
        let cmap = font.charmap();

        assert!(ALL.len() >= 311, "expected expanded desktop icon set, got {}", ALL.len());

        let mut seen_cps: HashMap<char, &str> = HashMap::new();
        let mut seen_names: HashMap<&str, char> = HashMap::new();
        for &(name, ch) in ALL {
            assert!(
                ('\u{e000}'..='\u{f8ff}').contains(&ch),
                "icon {name} (U+{:04X}) must lie in the Private Use Area",
                ch as u32
            );
            let gid = cmap.map(ch);
            assert_ne!(
                gid, 0,
                "icon {name} (U+{:04X}) is missing from Phosphor.ttf cmap (.notdef)",
                ch as u32
            );
            if let Some(prev) = seen_cps.insert(ch, name) {
                panic!("duplicate codepoint U+{:04X} for {prev} and {name}", ch as u32);
            }
            if let Some(prev) = seen_names.insert(name, ch) {
                panic!("duplicate icon name {name} (U+{:04X} and U+{:04X})", prev as u32, ch as u32);
            }
        }

        // Every `pub const NAME: char = ...;` in this source file must appear in `ALL`.
        let src = include_str!("phosphor.rs");
        let declared: Vec<&str> = src
            .lines()
            .filter_map(|line| {
                let rest = line.trim().strip_prefix("pub const ")?;
                let (name, ty) = rest.split_once(':')?;
                ty.trim_start().starts_with("char").then_some(name.trim())
            })
            .collect();
        for name in &declared {
            assert!(
                seen_names.contains_key(name),
                "pub const {name}: char is declared in phosphor.rs but missing from phosphor::ALL"
            );
        }
        assert_eq!(
            declared.len(),
            ALL.len(),
            "phosphor::ALL length ({}) must match declared pub const chars ({})",
            ALL.len(),
            declared.len()
        );
    }
}
