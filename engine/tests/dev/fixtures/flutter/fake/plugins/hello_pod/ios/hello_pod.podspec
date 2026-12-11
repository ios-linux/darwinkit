Pod::Spec.new do |s|
  s.name = 'hello_pod'
  s.version = '0.0.1'
  s.summary = 'A podspec-only plugin'
  s.homepage = 'https://example.com'
  s.license = { :type => 'BSD' }
  s.author = { 'x' => 'x@example.com' }
  s.source = { :path => '.' }
  s.source_files = 'Classes/**/*'
  s.dependency 'Flutter'
  s.platform = :ios, '13.0'
  s.pod_target_xcconfig = { 'DEFINES_MODULE' => 'YES' }
  s.swift_version = '5.0'
end
