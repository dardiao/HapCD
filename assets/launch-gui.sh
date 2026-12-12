#!/bin/sh
# HapCD.app 的启动器：双击 .app 时带 gui 参数打开界面。
# （hapcd 不带参数只打印用法就退出，所以 .app 不能直接把 hapcd 当主程序；
#  这个脚本是 .app 的主程序，exec 之后进程就是 hapcd 本身，更新器认到的路径不变。）
DIR="$(cd "$(dirname "$0")" && pwd)"
exec "$DIR/hapcd" gui
