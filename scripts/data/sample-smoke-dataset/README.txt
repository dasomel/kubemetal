KubeMetal sample smoke dataset
==============================

This directory was created by KubeMetal's "Create sample dataset" action.

It is a PIPELINE SMOKE SAMPLE, not real training data: 12 training lines and
4 validation lines of short question/answer text about KubeMetal itself. It is
for the text runtime (mlx-lm) only: use it to try the mlx_lm.lora fine-tune path
(data loading -> training -> adapter staging -> promotion). An adapter trained on
it is not useful for anything else.

It does NOT work with the vision runtime (mlx-vlm): mlx_vlm.lora needs rows with
"messages" (and "images") columns, and these rows only have "text".

Format: one JSON object per line with a "text" field.
  train.jsonl - training rows
  valid.jsonl - validation rows (required by mlx-lm)

To train on your own data, create another directory under your home folder with
the same files and point the fine-tune data path at it. KubeMetal never
overwrites this directory; delete it yourself if you no longer need it.

이 디렉터리는 파이프라인 스모크 테스트용 샘플이며 실제 학습 데이터가 아닙니다.
