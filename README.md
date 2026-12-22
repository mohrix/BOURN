
---

## 🆕 ما الجديد في v1.1

### 🔴 وضع ROOT — open code كامل
```bash
bourn --root        # أو داخل الجلسة:
/mode root
```
- كل الأدوات تُنفَّذ بلا سؤال — حتى الأوامر الحساسة
- الوكلاء الفرعيون يحصلون على صلاحيات كاملة
- للخروج: `/mode hybrid` أو `/mode autonomous`

### 🔌 ربط أي مزود من أي موقع
```bash
# من سطر الأوامر
bourn --provider-url "https://openrouter.ai/api/v1" \
      --provider-key "sk-or-..." \
      --provider-model "deepseek/deepseek-chat"

# من داخل الجلسة
/provider set https://api.deepseek.com/v1 sk-... deepseek-chat
/provider status
/provider clear
```
يعمل مع أي موقع OpenAI-compatible: OpenRouter · DeepSeek · Groq · Together · Gemini (عبر جسر OpenAI) · أي رابط تحطه — تحط الرابط والمفتاح واسم النموذج ويمشي.

### 📸 إنستغرام
```
/insta connect <token> [ig_user_id]   # ربط الحساب (يكتشف الـ id تلقائياً)
/insta profile                        # البروفايل والمؤشرات
/insta insights [limit]               # تحليل آخر المنشورات والتفاعل
/insta run                            # تنفيذ المنشورات المجدولة المستحقة
```
والوكيل نفسه يفهم `insta_manage` كأداة: نشر صور/فيديو Reels، جدولة بـ `publish_at` (epoch)، عرض قائمة الجدولة.

### ✨ Magic Voice — الأيقونة الصوتية
```
/magic
```
اضغط Enter وسجّل بصوتك (حتى 30 ثانية) — الصوت يُرسل للنموذج، يفهم طلبك وينفّذه. يحتاج `pkg install termux-api` أو `pkg install sox`.

## 📸 الأيقونة

![BOURN](assets/bourn-icon.png)
