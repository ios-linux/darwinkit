# Loaded into every `pod` run on Linux (the `pod` wrapper puts it in RUBYOPT). It answers the few things Podfiles
# and podspec helpers expect of a Mac; the SDK queries themselves (xcrun, xcodebuild -version) are answered by the
# PATH shims (x86sim tool xcrun, xcodebuild, plutil, ...), which the `pod` tool puts first on PATH.
require 'open3'

module OADCocoaPodsLinux
  # bsdtar takes member globs as they are; GNU tar (Linux's /usr/bin/tar) needs --wildcards for them. Expo's
  # precompiled-module check extracts '*.xcframework/Info.plist' with /usr/bin/tar and, with GNU tar, finds nothing.
  def self.tar_args(args)
    return args unless args[0].is_a?(String) && File.basename(args[0]) == 'tar'
    return args if args.include?('--wildcards')
    i = args.index.with_index { |a, n| n > 1 && a.is_a?(String) && !a.start_with?('-') && a.match?(/[*?\[]/) }
    return args unless i
    [*args[0...i], '--wildcards', *args[i..]]
  end
end

module Open3
  class << self
    %i[capture2 capture2e capture3 popen3 popen2 popen2e].each do |m|
      orig = instance_method(m)
      define_method(m) do |*args, **kw, &blk|
        env = args.first.is_a?(Hash) ? [args.shift] : []
        orig.bind(self).call(*env, *OADCocoaPodsLinux.tar_args(args), **kw, &blk)
      end
    end
  end
end

# After a successful `pod install` / `pod update`: what Xcode does with the workspace that Swift Build (the engine
# behind x86Sim's xcodebuild) needs spelled out in the project. Each fix is idempotent.
module OADCocoaPodsLinux
  def self.after_install(dir)
    require 'xcodeproj'
    projects = Dir.glob(File.join(dir, '*.xcodeproj')) + Dir.glob(File.join(dir, 'Pods', 'Pods.xcodeproj'))
    projects.each do |path|
      project = Xcodeproj::Project.open(path)
      changed = false
      project.native_targets.each do |target|
        # Swift package products in packageProductDependencies: Xcode links them even with no Frameworks build
        # file (React Native's spm_dependency only adds the dependency); Swift Build links only what the phase lists
        deps = target.package_product_dependencies
        next if deps.empty?
        phase = target.frameworks_build_phase
        linked = phase.files.map(&:product_ref).compact
        (deps - linked).each do |dep|
          bf = project.new(Xcodeproj::Project::Object::PBXBuildFile)
          bf.product_ref = dep
          phase.files << bf
          changed = true
          puts "[linux] #{target.name}: link package product #{dep.product_name}"
        end
      end
      # Icon Composer .icon folders `expo prebuild` adds with lastKnownFileType "unknown": Xcode still hands them to
      # actool, Swift Build only by their type
      project.files.each do |f|
        next unless f.path.to_s.end_with?('.icon') && f.last_known_file_type != 'folder.iconcomposer.icon'
        f.last_known_file_type = 'folder.iconcomposer.icon'
        f.explicit_file_type = nil
        changed = true
        puts "[linux] #{File.basename(path)}: #{f.path} is an Icon Composer icon"
      end
      project.save if changed
    end
    fix_scripts(dir)
    fix_react_native
    fix_constexpr_literals(dir)
  rescue StandardError => e
    warn "[linux] could not adjust the workspace for Swift Build: #{e.message}"
  end

  # CocoaPods' scripts in Target Support Files (the [CP] phases run them by their path), as Linux runs them; idempotent:
  # - the embed and strip scripts call /usr/bin/codesign; on Linux codesign is on PATH (x86Sim's shims)
  # - they start #!/bin/sh and are bash (set -o pipefail, function): macOS's /bin/sh is bash. Where /bin/sh is another
  #   shell (dash: Debian, Ubuntu: "set: Illegal option -o pipefail") they start #!/bin/bash
  def self.fix_scripts(dir, sh_is_bash = sh_is_bash?)
    bash = '/bin/bash' if !sh_is_bash && File.executable?('/bin/bash')
    Dir.glob(File.join(dir, 'Pods', 'Target Support Files', '**', '*.sh')).each do |script|
      text = File.read(script)
      fixed = text.gsub('/usr/bin/codesign', 'codesign')
      fixed = fixed.sub(%r{\A#!/bin/sh(?=\s)}, "#!#{bash}") if bash
      File.write(script, fixed) unless fixed == text
    end
  end

  # React Native's codegen phase ([CP-User] Generate Specs) copies its output with `/bin/cp -R -X`. -X is BSD cp's
  # "no extended attributes"; GNU cp refuses it ("invalid option -- 'X'") and copies none with -R anyway, so it goes.
  # The script is the one in the react-native package this Podfile loaded (node_modules); idempotent
  def self.fix_react_native(features = $LOADED_FEATURES)
    features.grep(%r{/scripts/react_native_pods\.rb\z}).uniq.each do |rb|
      script = File.join(File.dirname(rb), 'react_native_pods_utils', 'script_phases.sh')
      next unless File.file?(script)
      text = File.read(script)
      fixed = text.gsub(%r{(/bin/cp(?:[ \t]+-[A-Za-z]+)*?)[ \t]+-X(?=[ \t])}, '\\1')
      next if fixed == text
      File.write(script, fixed)
      puts "[linux] #{script}: /bin/cp without BSD's -X"
    end
  end

  # `static constexpr auto X = @17;`: Apple's clang makes number literals compile-time constants, the Swift
  # toolchain's clang does not ("constexpr variable must be initialized by a constant expression").
  # react-native-screens 4.16 to 4.23 has two (RNSScreenStackHeaderConfig.mm; 4.24 changed them as here). They become
  # `static NSNumber *const X = @17;`, initialized when the image loads. Only in the Objective-C++ of development pods
  # under node_modules (Podfile.lock's EXTERNAL SOURCES), never a project's own sources; idempotent
  CONSTEXPR_LITERAL = /\bconstexpr\s+auto\s+(\w+)\s*=\s*(@(?:-?[0-9][0-9.]*[A-Za-z]*|YES|NO))\s*;/

  def self.fix_constexpr_literals(dir)
    require 'yaml'
    lock = File.join(dir, 'Podfile.lock')
    return unless File.file?(lock)
    sources = (YAML.safe_load(File.read(lock), permitted_classes: [Symbol]) || {})['EXTERNAL SOURCES'] || {}
    roots = sources.values.filter_map { |s| s.is_a?(Hash) && (s[:path] || s[':path']) }.map { |p| File.expand_path(p.to_s, dir) }
    roots.select { |r| r.split(File::SEPARATOR).include?('node_modules') && File.directory?(r) }.uniq.each do |root|
      Dir.glob(File.join(root, '**', '*.mm')).each do |src|
        next if src.delete_prefix(root).split(File::SEPARATOR).include?('node_modules')
        text = File.read(src)
        next unless text.match?(CONSTEXPR_LITERAL)
        File.write(src, text.gsub(CONSTEXPR_LITERAL) { "NSNumber *const #{$1} = #{$2};" })
        puts "[linux] #{src}: constexpr Objective-C literals as NSNumber *const"
      end
    end
  end

  def self.sh_is_bash?
    File.basename(File.realpath('/bin/sh')) == 'bash'
  rescue SystemCallError
    false
  end
end

if %w[install update].include?(ARGV[0]) && File.basename($PROGRAM_NAME) == 'pod'
  at_exit { OADCocoaPodsLinux.after_install(Dir.pwd) if $!.nil? || ($!.is_a?(SystemExit) && $!.success?) }
end
