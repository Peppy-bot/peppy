---
title: Peppy 가이드
description: Peppy 사용을 시작하기 위한 가이드
---

이 가이드에서는 Peppy 설치 방법을 다루고, 시스템의 동작 방식을 이해할 수 있도록 노드를 직접 만드는 과정을 소개합니다.

빠르게 시작하고 싶다면 [빠른 시작](/ko/quickstart/)을 참고하세요. 코드를 한 줄도 작성하지 않고 세 단계만으로 브라우저에서 시뮬레이션 양팔 로봇을 실행할 수 있습니다.

Peppy는 Ubuntu 24.04 이상 및 이를 기반으로 한 Linux 배포판, Debian 13 이상(x86_64/aarch64, Ubuntu 24.04에서 테스트됨), Raspberry Pi OS(64비트, Debian 13 이상 기반), 그리고 macOS(Apple Silicon)에서 동작합니다. Raspberry Pi 보드 중에서는 Raspberry Pi 5, Pi 500, Compute Module 5를 지원합니다. Fedora나 Arch Linux를 비롯한 기타 Linux 배포판과 Ubuntu 22.04, Debian 12, 32비트 시스템, 구형 Raspberry Pi 보드는 지원하지 않으며, 설치 프로그램은 시스템을 변경하기 전에 실행을 중단합니다.

LLM 친화적인 문서 버전은 [`/llms.txt`](/llms.txt)와 [`/llms-full.txt`](/llms-full.txt)에서 확인할 수 있습니다.
