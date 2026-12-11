//! `x86sim tool intentbuilderc`: Apple's SiriKit intent definition compiler for Linux, with Swift Build's interface
//! (Intents.xcspec, IntentsCompiler.swift):
//!   compile -input FILE -output DIR [-classPrefix P]: DIR/<name>.intentdefinition, the bundle resource (the input's
//!     bytes: Apple's tool re-serializes and adds an INIntentHash per intent, which older files lack and load without)
//!   generate -input FILE -output DIR -language Swift [-classPrefix P] [-swiftVersion V] [-visibility V]
//!     [-moduleName M] [-dryRun]: one Swift file per intent (<Intent>Intent.swift), enum and type, in that order;
//!     prints their paths, one per line (-dryRun: only prints them).
//! The Swift is byte-identical to Xcode 27.0's intentbuilderc (27A266a) on Mastodon's intent definitions.
use anyhow::{bail, Context, Result};
use plist::{Dictionary, Value};
use std::ffi::OsString;
use std::path::Path;

const USAGE: &str = "Usage: intentbuilderc compile -input <path> -output <path> [-classPrefix <classprefix>]
       intentbuilderc generate -input <path> -output <path> -language <language> [-classPrefix <classprefix>] [-swiftVersion <swiftversion>] [-visibility <visibility>] [-moduleName <modulename>] [-dryRun]
Options:
    -input PATH                              Compile the intent definition file at PATH
    -output PATH                             Output directory
    -language NAME                           Language of generated classes (\"Objective-C\", \"Swift\")
    -classPrefix NAME                        Class prefix to use for the generated classes
    -swiftVersion NAME                       Version of Swift to use for the generated classes
    -visibility (public, private, project)   Visibility attribute for the generated classes
    -moduleName NAME                         The name of the module that contains generated classes
    -dryRun                                  If specified, no code generation will be performed.";

const AVAIL12: &str = "@available(iOS 12.0, macOS 11.0, watchOS 5.0, *) @available(tvOS, unavailable)";
const AVAIL13: &str = "@available(iOS 13.0, macOS 11.0, watchOS 6.0, *)";
const AVAIL13_BOOL: &str = "@available(iOS 13.0, macOS 10.16, watchOS 6.0, *)";
const AVAIL14: &str = "@available(iOS 14.0, macOS 11.0, watchOS 7.0, *)";

pub fn run(argv: Vec<OsString>) -> Result<i32> {
    let argv: Vec<String> = argv.into_iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let usage = |msg: &str| -> Result<i32> {
        eprintln!("{USAGE}");
        bail!("{msg}")
    };
    let sub = argv.first().map(String::as_str);
    if !matches!(sub, Some("compile" | "generate")) {
        if argv.is_empty() {
            bail!("No arguments were given");
        }
        return usage("Unknown command");
    }
    let mut o = std::collections::HashMap::new();
    let mut dry_run = false;
    let mut it = argv[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-dryRun" => dry_run = true,
            "-input" | "-output" | "-language" | "-classPrefix" | "-swiftVersion" | "-visibility" | "-moduleName" => match it.next() {
                Some(v) => drop(o.insert(&a[1..], v.as_str())),
                None => return usage(&format!("Missing value for {a}")),
            },
            _ => return usage(&format!("Unknown argument: {a}")),
        }
    }
    let (Some(&input), Some(&output)) = (o.get("input"), o.get("output")) else {
        return usage(if sub == Some("generate") { "Missing input, output or language" } else { "Missing input or output" });
    };
    if sub == Some("compile") {
        load(Path::new(input))?;
        let name = super::xcbuild::path::basename(input);
        let dst = Path::new(output).join(format!("{}.intentdefinition", name.strip_suffix(".intentdefinition").unwrap_or(name)));
        std::fs::create_dir_all(output)?;
        std::fs::copy(input, &dst).with_context(|| dst.display().to_string())?;
        return Ok(0);
    }
    match o.get("language").copied() {
        None => return usage("Missing input, output or language"),
        Some("Swift") => {}
        Some("Objective-C") => bail!("Objective-C code generation is not supported on this platform"),
        Some(_) => return usage("Incorrect language, should be \"Objective-C\" or \"Swift\""),
    }
    for p in generate(Path::new(input), output, dry_run)? {
        println!("{p}");
    }
    Ok(0)
}

/// Writes the Swift files of one intent definition into `out` (not with `dry_run`); their paths
pub fn generate(input: &Path, out: &str, dry_run: bool) -> Result<Vec<String>> {
    let m = load(input)?;
    let list = |k: &str| m.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary).collect::<Vec<_>>();
    let mut files = vec![];
    for d in list("INIntents") {
        files.push(intent_file(&Intent::new(d))?);
    }
    files.extend(list("INEnums").into_iter().map(enum_file));
    for d in list("INTypes") {
        files.push(type_file(d)?);
    }
    use super::xcbuild::path::{join, normpath};
    let paths: Vec<String> = files.iter().map(|(n, _)| normpath(&join(out, n))).collect();
    if !dry_run {
        std::fs::create_dir_all(out).with_context(|| out.to_string())?;
        for ((_, text), p) in files.iter().zip(&paths) {
            std::fs::write(p, text).with_context(|| p.clone())?;
        }
    }
    Ok(paths)
}

fn load(path: &Path) -> Result<Dictionary> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if !path.is_file() {
        bail!("{}: The file \u{201c}{name}\u{201d} doesn\u{2019}t exist.", path.display());
    }
    match plist::Value::from_file(path).with_context(|| name.to_string())? {
        Value::Dictionary(d) => Ok(d),
        _ => bail!("{name}: not a dictionary"),
    }
}

fn s<'a>(d: &'a Dictionary, k: &str) -> Option<&'a str> {
    d.get(k)?.as_string()
}

fn b(d: &Dictionary, k: &str) -> bool {
    d.get(k).and_then(Value::as_boolean).unwrap_or(false)
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// One INIntentParameter* / INIntentResponseParameter* dictionary
struct Param {
    name: String,
    ty: String,
    obj: Option<String>,
    enum_ty: Option<String>,
    multi: bool,
    resolves: bool,
    dynamic: bool,
    search: bool,
}

impl Param {
    fn new(d: &Dictionary) -> Param {
        let either = |a: &str, b: &str| s(d, a).or(s(d, b)).map(String::from);
        Param {
            name: either("INIntentParameterName", "INIntentResponseParameterName").unwrap_or_default(),
            ty: either("INIntentParameterType", "INIntentResponseParameterType").unwrap_or_default(),
            obj: either("INIntentParameterObjectType", "INIntentResponseParameterObjectType"),
            enum_ty: s(d, "INIntentParameterEnumType").map(String::from),
            multi: d.get("INIntentParameterSupportsMultipleValues").or(d.get("INIntentResponseParameterSupportsMultipleValues")).and_then(Value::as_boolean).unwrap_or(false),
            resolves: b(d, "INIntentParameterSupportsResolution"),
            dynamic: b(d, "INIntentParameterSupportsDynamicEnumeration"),
            search: b(d, "INIntentParameterSupportsSearch"),
        }
    }

    fn is_object(&self) -> bool {
        self.obj.is_some() || self.ty == "Object"
    }

    /// The property's type as written (optional unless an enum)
    fn swift_type(&self) -> Result<String> {
        if let Some(e) = &self.enum_ty {
            return Ok(if self.multi { format!("[{e}]?") } else { e.clone() });
        }
        let t = if self.is_object() {
            self.obj.as_deref().unwrap_or("INObject")
        } else {
            match self.ty.as_str() {
                "String" => "String",
                "Boolean" | "Integer" | "Double" | "Float" | "Duration" => "NSNumber",
                "Date" => "NSDate",
                "URL" => "URL",
                "DecimalNumber" => "NSDecimalNumber",
                "Location" => "CLPlacemark",
                "Person" => "INPerson",
                t => bail!("unsupported parameter type: {t}"),
            }
        };
        Ok(if self.multi { format!("[{t}]?") } else { format!("{t}?") })
    }

    fn resolution_result(&self) -> String {
        if let Some(e) = &self.enum_ty {
            return format!("{e}ResolutionResult");
        }
        if self.is_object() {
            let t = self.obj.as_deref().unwrap_or("INObject");
            return if self.multi { format!("[{t}ResolutionResult]") } else { format!("{t}ResolutionResult") };
        }
        let t = match self.ty.as_str() {
            "Location" => "Placemark",
            t @ ("String" | "Boolean" | "Integer" | "Double" | "Float" | "Date" | "URL" | "Duration" | "DecimalNumber" | "Person") => t,
            _ => "Intent",
        };
        format!("IN{t}ResolutionResult")
    }

    /// The property line, with the availability its type needs
    fn property(&self) -> Result<String> {
        let t = self.swift_type()?;
        let avail = if t == "NSNumber?" {
            Some(AVAIL13_BOOL)
        } else if !(self.enum_ty.is_some() && !self.multi || t == "String?" || t == "[String]?" || self.is_object()) {
            Some(AVAIL13)
        } else {
            None
        };
        let body = format!("    @NSManaged public var {}: {t}", self.name);
        Ok(avail.map_or(body.clone(), |a| format!("    {a}\n{body}")))
    }

    /// The element type of its dynamic options
    fn option_type(&self, string: &str) -> String {
        self.obj.clone().unwrap_or_else(|| if self.ty == "String" { string } else { "INObject" }.into())
    }
}

struct Intent {
    name: String,
    params: Vec<Param>,
    out_params: Vec<Param>,
    widgets: bool,
    failure_format: String,
}

impl Intent {
    fn new(d: &Dictionary) -> Intent {
        let params = |d: &Dictionary, k: &str| d.get(k).and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary).map(Param::new).collect();
        let empty = Dictionary::new();
        let resp = d.get("INIntentResponse").and_then(Value::as_dictionary).unwrap_or(&empty);
        let codes = resp.get("INIntentResponseCodes").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary);
        Intent {
            name: s(d, "INIntentName").unwrap_or_default().into(),
            params: params(d, "INIntentParameters"),
            out_params: params(resp, "INIntentResponseParameters"),
            widgets: b(d, "INIntentEligibleForWidgets"),
            failure_format: codes
                .into_iter()
                .find(|c| s(c, "INIntentResponseCodeName") == Some("failure"))
                .map(|c| s(c, "INIntentResponseCodeFormatString").unwrap_or_default().into())
                .unwrap_or_default(),
        }
    }
}

fn header(name: &str) -> String {
    format!("//\n// {name}.swift\n//\n// This file was automatically generated and should not be edited.\n//\n\n#if canImport(Intents)\n\nimport Intents\n\n")
}

const FOOTER: &str = "#endif\n";

/// Property declarations as intentbuilderc joins them: blank lines around those with an availability
fn prop_block(params: &[Param]) -> Result<String> {
    let lines = params.iter().map(Param::property).collect::<Result<Vec<_>>>()?;
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            out.push('\n');
            if l.starts_with("    @available") || lines[i - 1].starts_with("    @available") {
                out.push('\n');
            }
        }
        out.push_str(l);
    }
    Ok(out)
}

fn intent_class(it: &Intent) -> Result<String> {
    let body = if it.params.is_empty() { "\n\n".into() } else { format!("\n\n{}\n\n", prop_block(&it.params)?) };
    Ok(format!("{AVAIL12}\n@objc({0}Intent)\npublic class {0}Intent: INIntent {{{body}}}", it.name))
}

fn resolution_section(it: &Intent, params: &[&Param]) -> String {
    let n = &it.name;
    let items: Vec<String> = params
        .iter()
        .map(|p| {
            let (c, r) = (cap(&p.name), p.resolution_result());
            format!(
                "    {AVAIL13}\n    @available(*, renamed: \"resolve{c}(for:)\")\n    @objc(resolve{c}For{n}:withCompletion:)\n    func resolve{c}(for intent: {n}Intent, with completion: @escaping ({r}) -> Swift.Void)\n\n    {AVAIL13}\n    @objc(resolve{c}For{n}:withCompletion:)\n    func resolve{c}(for intent: {n}Intent) async -> {r}"
            )
        })
        .collect();
    format!("    /*!\n     @abstract Resolution methods - Determine if this intent is ready for the next step (confirmation)\n     @discussion Called to make sure the app extension is capable of handling this intent in its current form. This method is for validating if the intent needs any further fleshing out.\n\n     @param  intent The input intent\n     @param  completion The response block contains an INIntentResolutionResult for the parameter being resolved\n\n     @see INIntentResolutionResult\n     */\n{}", items.join("\n\n"))
}

fn dynamic_section(it: &Intent, params: &[&Param]) -> String {
    let n = &it.name;
    let term_doc = if params.iter().any(|p| p.search) { "     @param  searchTerm The search term\n" } else { "" };
    let items: Vec<String> = params
        .iter()
        .map(|p| {
            let (c, e) = (cap(&p.name), p.option_type("NSString"));
            let (sig, sel, renamed) = if p.search { (", searchTerm: String?", "searchTerm:", "(for:searchTerm:)") } else { ("", "", "(for:)") };
            format!(
                "    {AVAIL14}\n    @available(*, renamed: \"provide{c}OptionsCollection{renamed}\")\n    @objc(provide{c}OptionsCollectionFor{n}:{sel}withCompletion:)\n    func provide{c}OptionsCollection(for intent: {n}Intent{sig}, with completion: @escaping (INObjectCollection<{e}>?, Error?) -> Swift.Void)\n\n    {AVAIL14}\n    @objc(provide{c}OptionsCollectionFor{n}:{sel}withCompletion:)\n    func provide{c}OptionsCollection(for intent: {n}Intent{sig}) async throws -> INObjectCollection<{e}>"
            )
        })
        .collect();
    format!("    /*!\n     @abstract Dynamic options methods - provide options for the parameter at runtime\n     @discussion Called to query dynamic options for the parameter and this intent in its current form.\n\n     @param  intent The input intent\n{term_doc}     @param  completion The response block contains options for the parameter\n     */\n{}", items.join("\n\n"))
}

fn confirm_section(n: &str) -> String {
    let i = format!("{n}Intent");
    format!("    @available(*, renamed: \"confirm(intent:)\")\n    @objc(confirm{n}:completion:)\n    optional func confirm(intent: {i}, completion: @escaping ({i}Response) -> Swift.Void)\n\n    /*!\n     @abstract Confirmation method - Validate that this intent is ready for the next step (i.e. handling)\n     @discussion Called prior to asking the app to handle the intent. The app should return a response object that contains additional information about the intent, which may be relevant for the system to show the user prior to handling. If unimplemented, the system will assume the intent is valid, and will assume there is no additional information relevant to this intent.\n\n     @param  intent The input intent\n     @param  completion The response block contains a {i}Response containing additional details about the intent that may be relevant for the system to show the user prior to handling.\n\n     @see {i}Response\n     */\n    {AVAIL13}\n    @objc(confirm{n}:completion:)\n    optional func confirm(intent: {i}) async -> {i}Response")
}

/// The handle methods: required (completion variant first, the doc above the async one) unless the intent is
/// eligible for widgets (doc first, both optional)
fn handling_section(it: &Intent) -> String {
    let n = &it.name;
    let i = format!("{n}Intent");
    let doc = format!("    /*!\n     @abstract Handling method - Execute the task represented by the {i} that's passed in\n     @discussion Called to actually execute the intent. The app must return a response for this intent.\n\n     @param  intent The input intent\n     @param  completion The response handling block takes a {i}Response containing the details of the result of having executed the intent\n\n     @see  {i}Response\n     */");
    let completion = |opt: &str| {
        format!("    @available(*, renamed: \"handle(intent:)\")\n    @objc(handle{n}:completion:)\n    {opt}func handle(intent: {i}, completion: @escaping ({i}Response) -> Swift.Void)\n    \n")
    };
    let asynchronous = |opt: &str| format!("    {AVAIL13}\n    @objc(handle{n}:completion:)\n    {opt}func handle(intent: {i}) async -> {i}Response");
    if it.widgets {
        format!("{doc}\n{}{}", completion("optional "), asynchronous("optional "))
    } else {
        format!("{}{doc}\n{}", completion(""), asynchronous(""))
    }
}

fn defaults_section(n: &str, params: &[&Param]) -> String {
    let items: Vec<String> = params
        .iter()
        .map(|p| {
            let t = p.option_type("String");
            let t = if p.multi { format!("[{t}]?") } else { format!("{t}?") };
            let c = cap(&p.name);
            format!("    {AVAIL14}\n    @objc(default{c}For{n}:)\n    optional func default{c}(for intent: {n}Intent) -> {t}")
        })
        .collect();
    format!("    /*!\n     @abstract Default values for parameters with dynamic options\n     @discussion Called to query the parameter default value.\n     */\n{}", items.join("\n\n"))
}

fn deprecated_section(n: &str, params: &[&Param]) -> String {
    let items: Vec<String> = params
        .iter()
        .map(|p| {
            let (c, t) = (cap(&p.name), p.option_type("String"));
            format!("    @available(iOS, introduced: 13.0, deprecated: 14.0, message: \"\")\n    @available(watchOS, introduced: 6.0, deprecated: 7.0, message: \"\")\n    @objc(provide{c}OptionsFor{n}:withCompletion:)\n    optional func provide{c}Options(for intent: {n}Intent, with completion: @escaping ([{t}]?, Error?) -> Swift.Void)")
        })
        .collect();
    format!("    /*!\n     @abstract Deprecated dynamic options methods.\n     */\n{}", items.join("\n\n"))
}

fn intent_protocol(it: &Intent) -> String {
    let i = format!("{}Intent", it.name);
    let resolving: Vec<&Param> = it.params.iter().filter(|p| p.resolves).collect();
    let dynamic: Vec<&Param> = it.params.iter().filter(|p| p.dynamic).collect();
    let mut sections = vec![];
    if !it.widgets {
        sections.push(handling_section(it));
    }
    if !resolving.is_empty() {
        sections.push(resolution_section(it, &resolving));
    }
    if !dynamic.is_empty() {
        sections.push(dynamic_section(it, &dynamic));
    }
    sections.push(confirm_section(&it.name));
    if it.widgets {
        sections.push(handling_section(it));
    }
    if !dynamic.is_empty() {
        sections.push(defaults_section(&it.name, &dynamic));
        sections.push(deprecated_section(&it.name, &dynamic));
    }
    format!("/*!\n @abstract Protocol to declare support for handling a {i}. By implementing this protocol, a class can provide logic for resolving, confirming and handling the intent.\n @discussion The minimum requirement for an implementing class is that it should be able to handle the intent. The confirmation method is optional. The handling method is always called last, after confirming the intent.\n */\n{AVAIL12}\n@objc({i}Handling)\npublic protocol {i}Handling: NSObjectProtocol {{\n\n{}\n\n}}", sections.join("\n\n"))
}

fn response_code_enum(n: &str) -> String {
    format!("/*!\n @abstract Constants indicating the state of the response.\n */\n{AVAIL12}\n@objc public enum {n}IntentResponseCode: Int {{\n    case unspecified = 0\n    case ready\n    case continueInApp\n    case inProgress\n    case success\n    case failure\n    case failureRequiringAppLaunch\n}}")
}

fn response_class(it: &Intent) -> Result<String> {
    let i = format!("{}Intent", it.name);
    let mut parts = vec![];
    let props = prop_block(&it.out_params)?;
    if !props.is_empty() {
        parts.push(props);
    }
    parts.push(format!("    /*!\n     @abstract The response code indicating your success or failure in confirming or handling the intent.\n     */\n    @objc public fileprivate(set) var code: {i}ResponseCode = .unspecified"));
    parts.push(format!("    /*!\n     @abstract Initializes the response object with the specified code and user activity object.\n     @discussion The app extension has the option of capturing its private state as an NSUserActivity and returning it as the 'currentActivity'. If the app is launched, an NSUserActivity will be passed in with the private state. The NSUserActivity may also be used to query the app's UI extension (if provided) for a view controller representing the current intent handling state. In the case of app launch, the NSUserActivity will have its activityType set to the name of the intent. This intent object will also be available in the NSUserActivity.interaction property.\n\n     @param  code The response code indicating your success or failure in confirming or handling the intent.\n     @param  userActivity The user activity object to use when launching your app. Provide an object if you want to add information that is specific to your app. If you specify nil, the system automatically creates a user activity object for you, sets its type to the class name of the intent being handled, and fills it with an INInteraction object containing the intent and your response.\n     */\n    @objc(initWithCode:userActivity:)\n    public convenience init(code: {i}ResponseCode, userActivity: NSUserActivity?) {{\n        self.init()\n        self.code = code\n        self.userActivity = userActivity\n    }}"));
    // the static failure convenience, when the failure format interpolates one String output parameter
    // ("Posting failed. ${failureReason}")
    let refs: Vec<&str> = regex_lite::Regex::new(r"\$\{(\w+)\}").unwrap().captures_iter(&it.failure_format).map(|c| c.get(1).unwrap().as_str()).collect();
    if let [r] = refs[..] {
        if it.out_params.iter().any(|p| p.name == r && p.obj.is_none() && p.ty == "String") {
            parts.push(format!("    /*!\n     @abstract Initializes and returns the response object with the failure code.\n     */\n    @objc(failureIntentResponseWith{}:)\n    public static func failure({r}: String) -> {i}Response {{\n        let intentResponse = {i}Response(code: .failure, userActivity: nil)\n        intentResponse.{r} = {r}\n        return intentResponse\n    }}", cap(r)));
        }
    }
    Ok(format!("{AVAIL12}\n@objc({i}Response)\npublic class {i}Response: INIntentResponse {{\n\n{}\n\n}}", parts.join("\n\n")))
}

fn intent_file(it: &Intent) -> Result<(String, String)> {
    let blocks = [intent_class(it)?, intent_protocol(it), response_code_enum(&it.name), response_class(it)?];
    Ok((format!("{}Intent.swift", it.name), format!("{}{}\n\n{FOOTER}", header(&format!("{}Intent", it.name)), blocks.join("\n\n"))))
}

fn enum_file(d: &Dictionary) -> (String, String) {
    let n = s(d, "INEnumName").unwrap_or_default();
    let values = d.get("INEnumValues").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary).enumerate();
    let cases: Vec<String> =
        values.map(|(i, v)| format!("    case `{}` = {}", s(v, "INEnumValueName").unwrap_or_default(), v.get("INEnumValueIndex").and_then(Value::as_signed_integer).unwrap_or(i as i64))).collect();
    let code = format!(
        "{AVAIL12}\n@objc public enum {n}: Int {{\n{}\n}}\n\n{AVAIL13} @available(tvOS, unavailable)\n@objc({n}ResolutionResult)\npublic class {n}ResolutionResult: INEnumResolutionResult {{\n\n    // This resolution result is for when the app extension wants to tell Siri to proceed, with a given {n}. The resolvedValue can be different than the original {n}. This allows app extensions to apply business logic constraints.\n    // Use notRequired() to continue with a 'nil' value.\n    @objc(successWithResolved{n}:)\n    public class func success(with resolvedValue: {n}) -> Self {{\n        return __success(withResolvedValue: resolvedValue.rawValue)\n    }}\n\n    // This resolution result is to ask Siri to confirm if this is the value with which the user wants to continue.\n    @objc(confirmationRequiredWith{n}ToConfirm:)\n    public class func confirmationRequired(with valueToConfirm: {n}) -> Self {{\n        return __confirmationRequiredWithValue(toConfirm: valueToConfirm.rawValue)\n    }}\n}}",
        cases.join("\n")
    );
    (format!("{n}.swift"), format!("{}{code}\n\n{FOOTER}", header(n)))
}

fn type_file(d: &Dictionary) -> Result<(String, String)> {
    let n = s(d, "INTypeName").unwrap_or_default();
    let mut props = vec![];
    // the default properties are INObject's
    for p in d.get("INTypeProperties").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_dictionary).filter(|p| !b(p, "INTypePropertyDefault")) {
        let base = match s(p, "INTypePropertyType").unwrap_or_default() {
            t @ ("String" | "URL") => t,
            "Integer" | "Double" | "Boolean" => "NSNumber",
            "Date" => "NSDate",
            t => bail!("unsupported type property type: {t}"),
        };
        let t = if b(p, "INTypePropertySupportsMultipleValues") { format!("[{base}]?") } else { format!("{base}?") };
        props.push(format!("    {AVAIL13}\n    @NSManaged public var {}: {t}", s(p, "INTypePropertyName").unwrap_or_default()));
    }
    let code = format!(
        "{AVAIL12}\n@objc({n})\npublic class {n}: INObject {{\n\n{}\n\n    override public class var supportsSecureCoding: Bool {{ true }}\n\n}}\n\n{AVAIL13} @available(tvOS, unavailable)\n@objc({n}ResolutionResult)\npublic class {n}ResolutionResult: INObjectResolutionResult {{\n\n    // This resolution result is for when the app extension wants to tell Siri to proceed, with a given {n}. The resolvedValue can be different than the original {n}. This allows app extensions to apply business logic constraints.\n    // Use notRequired() to continue with a 'nil' value.\n    @objc(successWithResolved{n}:)\n    public class func success(with resolvedObject: {n}) -> Self {{\n        return super.success(with: resolvedObject)\n    }}\n\n    // This resolution result is to ask Siri to disambiguate between the provided {n}.\n    @objc(disambiguationWith{n}sToDisambiguate:)\n    public class func disambiguation(with objectsToDisambiguate: [{n}]) -> Self {{\n        return super.disambiguation(with: objectsToDisambiguate)\n    }}\n\n    // This resolution result is to ask Siri to confirm if this is the value with which the user wants to continue.\n    @objc(confirmationRequiredWith{n}ToConfirm:)\n    public class func confirmationRequired(with objectToConfirm: {n}?) -> Self {{\n        return super.confirmationRequired(with: objectToConfirm)\n    }}\n\n    @available(*, unavailable)\n    override public class func success(with resolvedObject: INObject) -> Self {{\n        fatalError()\n    }}\n\n    @available(*, unavailable)\n    override public class func disambiguation(with objectsToDisambiguate: [INObject]) -> Self {{\n        fatalError()\n    }}\n\n    @available(*, unavailable)\n    override public class func confirmationRequired(with objectToConfirm: INObject?) -> Self {{\n        fatalError()\n    }}\n\n}}",
        props.join("\n\n")
    );
    Ok((format!("{n}.swift"), format!("{}{code}\n\n{FOOTER}", header(n))))
}
