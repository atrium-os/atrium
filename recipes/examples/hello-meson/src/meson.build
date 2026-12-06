project('hello-meson', 'c', version: '0.1.0')

greeting_tag = get_option('greeting_tag')
enable_banner = get_option('enable_banner')

hellomeson = shared_library(
  'hellomeson',
  'helper.c',
  install: true,
)

c_defs = ['-DHELLO_GREETING_TAG="' + greeting_tag + '"']
if enable_banner
  c_defs += ['-DHELLO_ENABLE_BANNER=1']
else
  c_defs += ['-DHELLO_ENABLE_BANNER=0']
endif

executable(
  'hello-meson',
  'main.c',
  c_args: c_defs,
  link_with: hellomeson,
  install: true,
  install_rpath: '$ORIGIN/../lib',
)
