# Loaded into fastlane on Linux (`x86sim tool fastlane` puts it in RUBYOPT): fastlane looks for Xcode only on a Mac;
# here "Xcode" is x86Sim's xcodebuild (Swift Build + x86Sim) found on PATH, and its Developer dir the one
# `xcode-select -p` gives, so gym, scan and the other xcodebuild-driven actions run their usual commands.
module X86SimFastlaneLinux
  def self.version
    @version ||= `xcodebuild -version 2>/dev/null`[/Xcode (\d+(?:\.\d+)*)/, 1]
  end

  def self.developer
    @developer ||= `xcode-select -p 2>/dev/null`.strip + '/'
  end

  # fastlane defines these in FastlaneCore::Helper's module body; replace them once that body has run
  def self.patch(helper)
    helper.define_singleton_method(:xcode_path) { X86SimFastlaneLinux.developer }
    helper.define_singleton_method(:xcode_version) { X86SimFastlaneLinux.version }
  end
end

TracePoint.new(:end) do |tp|
  if defined?(FastlaneCore::Helper) && tp.self.equal?(FastlaneCore::Helper)
    X86SimFastlaneLinux.patch(FastlaneCore::Helper)
  end
end.enable
